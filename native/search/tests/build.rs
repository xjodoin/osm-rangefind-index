use anyhow::Result;
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::Path,
};

fn fixture() -> [Value; 2] {
    [
        json!({"id":"node/1","name":"Montréal","search_name":"Montréal","geo_lat":45.5,"geo_lon":-73.5,"lat":45.5,"lon":-73.5,"category":"place","type":"city","population":1500000,"prominence":10,"aliases":["Montreal","YUL"],"body":"canada quebec"}),
        json!({"id":"node/2","name":"Café Rose","search_name":"Café Rose","geo_lat":45.501,"geo_lon":-73.5,"lat":45.501,"lon":-73.5,"category":"amenity","type":"cafe","address":"10 Rue Barbier","address_search":"10 rue Barbier Montreal","house_number":"10","street":"Rue Barbier","city":"Montréal","postcode":"H3S 4C4","details":{"brand":"Rose"}}),
    ]
}

fn read(path: impl AsRef<Path>) -> Result<Value> {
    Ok(serde_json::from_reader(File::open(path)?)?)
}

#[test]
fn merged_gzip_members_and_scoring_stats() -> Result<()> {
    let base = tempfile::tempdir()?;
    let path = base.path().join("places.jsonl.gz");
    let out = base.path().join("index");
    let mut data = Vec::new();
    for doc in fixture() {
        let mut gzip = GzEncoder::new(&mut data, Compression::fast());
        writeln!(gzip, "{doc}\n")?;
        gzip.finish()?;
    }
    fs::write(&path, &data)?;
    let stats = base.path().join("scoring.json");
    rf_search::stats(&[("canada".to_owned(), path.clone())], &stats)?;
    let summary = read(&stats)?;
    assert_eq!(summary["total"], 2);
    assert_eq!(
        summary["inputs"][0]["bbox"],
        json!([45.5, -73.5, 45.501, -73.5])
    );
    let config = json!({"meta":{"region":"canada"},"scoringStats":stats});
    let m = rf_search::build(&path, &out, &config)?;
    assert_eq!(m["stats"]["terms"], summary["df_terms"]);
    assert_eq!(m["total"], 2);
    assert_eq!(m["meta"]["region"], "canada");
    assert_eq!(m["initial_results"][1]["name"], "Café Rose");
    assert_eq!(m["geo"]["fields"]["location"]["total"], 2);
    assert_eq!(read(out.join("manifest.min.json"))?, m);
    let full = read(out.join("manifest.json"))?;
    for group in [
        "terms",
        "docs",
        "facets",
        "docValues",
        "docValueSorted",
        "geo",
        "authority",
    ] {
        assert!(
            !full["object_store"]["pack_table"][group]
                .as_array()
                .unwrap()
                .is_empty(),
            "{group}"
        );
    }
    let mut terms = String::new();
    GzDecoder::new(File::open(out.join("_build/terms.jsonl.gz"))?).read_to_string(&mut terms)?;
    let terms: Vec<String> = terms
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<_>>()?;
    assert_eq!(terms.len(), m["stats"]["terms"].as_u64().unwrap() as usize);
    assert!(terms
        .windows(2)
        .all(|w| w[0].encode_utf16().cmp(w[1].encode_utf16()).is_lt()));
    assert!(terms.iter().any(|t| t == "cafe"));
    let ptr = &m["docs"]["pointers"];
    let bytes = fs::read(out.join(ptr["file"].as_str().unwrap()))?;
    assert_eq!(&bytes[..4], b"RFPD");
    assert!(ptr["recordBytes"].as_u64().unwrap() < 46);
    assert_eq!(
        bytes.len(),
        ptr["dataOffset"].as_u64().unwrap() as usize
            + ptr["recordBytes"].as_u64().unwrap() as usize * 2
    );
    assert_eq!(hex::encode(Sha256::digest(&bytes)), ptr["content_hash"]);
    assert!(rf_search::build(&path, &out, &config).is_err());
    assert_eq!(read(out.join("manifest.json"))?, full);
    // A truncated final member must be a hard error, even after valid rows.
    fs::write(&path, &data[..data.len() - 6])?;
    let bad = base.path().join("truncated");
    assert!(rf_search::build(&path, &bad, &config).is_err());
    assert!(!bad.join("manifest.min.json").exists());
    Ok(())
}

#[test]
fn rejects_empty_or_malformed_corpus() -> Result<()> {
    let base = tempfile::tempdir()?;
    let file = base.path().join("corpus");
    for (i, data) in ["", "\n \r\n", "{", "{}", r#"{"id":""}"#]
        .iter()
        .enumerate()
    {
        fs::write(&file, data)?;
        let out = base.path().join(i.to_string());
        assert!(rf_search::build(&file, &out, &Value::Null).is_err());
        assert!(!out.join("manifest.json").exists());
    }
    Ok(())
}

#[test]
fn generations_wrap_replace_and_compact() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = |name: &str| tmp.path().join(name);
    let mut docs = fixture().to_vec();
    let write = |file: &str, docs: &[Value]| {
        fs::write(
            path(file),
            docs.iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
    };
    write("before", &docs)?;
    rf_search::stats(&[("places".into(), path("before"))], &path("stats.json"))?;
    let mut config = json!({"scoringStats":path("stats.json"),"maxDeltaRatio":1.});
    let original = rf_search::build(&path("before"), &path("base"), &config)?;
    let update = |dir: &str, old: &str, new: &str, dest: &str, config: &Value| {
        rf_search::update(&path(dir), &path(old), &path(new), &path(dest), config)
    };
    docs[0]["name"] = json!("Laval");
    docs[0]["search_name"] = json!("Laval");
    docs.push(json!({"id":"node/3","name":"Moncton","search_name":"Moncton","type":"city","category":"place"}));
    docs.swap(0, 2);
    write("after", &docs)?;
    let gen = update("base", "before", "after", "g1", &config)?;
    assert_eq!(gen["total"], 3);
    for key in ["analysis", "numbers", "booleans", "geo"] {
        assert_eq!(gen[key], original[key]);
    }
    assert_eq!(gen["features"]["facetSummaryUint32"], true);
    let defaults = update(
        "base",
        "before",
        "after",
        "limited",
        &json!({"scoringStats":path("stats.json")}),
    )?;
    assert!(defaults["generations"].is_null());
    let mut limits = config.clone();
    limits["maxGenerations"] = json!(1);
    assert!(update("base", "before", "after", "capped", &limits)?["generations"].is_null());
    let mixed = vec![docs[1].clone(), docs[0].clone()];
    write("mixed", &mixed)?;
    assert!(update("base", "before", "mixed", "compacted", &config)?["generations"].is_null());
    limits["maxGenerations"] = json!(6);
    limits["maxDeletedRatio"] = json!(0.5);
    let exact = update("base", "before", "mixed", "tombstoned", &limits)?;
    assert_eq!(exact["total"], 2);
    assert_eq!(exact["generations"][0]["tombstones"], json!([0]));
    assert_eq!(gen["generations"][0]["tombstones"], json!([0]));
    assert_eq!(gen["generations"][1]["total"], 2);
    assert_eq!(read(path("base/manifest.min.json"))?, original);
    assert_eq!(read(path("g1/manifest.gen0000.min.json"))?, original);
    let mut suggestions = String::new();
    GzDecoder::new(File::open(path("g1/_build/suggest.jsonl.gz"))?)
        .read_to_string(&mut suggestions)?;
    for line in suggestions.lines() {
        let entry: Value = serde_json::from_str(line)?;
        assert_eq!(entry[3], 0);
    }
    let unchanged = update("g1", "after", "after", "same", &config)?;
    assert_eq!(gen["generations"], unchanged["generations"]);
    docs[2]["name"] = json!("Brossard");
    docs[2]["search_name"] = json!("Brossard");
    write("again", &docs)?;
    let next = update("g1", "after", "again", "g2", &config)?;
    assert_eq!(next["generations"][1]["tombstones"], json!([1]));
    assert_eq!(next["generations"][2]["total"], 1);
    let deleted = update("g2", "again", "before", "deleted", &config)?;
    assert!(deleted["generations"].is_null());
    assert_eq!(deleted["total"], 2);
    // A stale source and pruned unpublished bases force a full rebuild.
    let stale = update("base", "again", "after", "stale", &config)?;
    assert!(stale["generations"].is_null());
    fs::remove_dir_all(path("base/docs/packs"))?;
    let compact = update("base", "before", "after", "local", &config)?;
    assert!(compact["generations"].is_null());
    config["remoteBase"] = json!(true);
    let remote = update("base", "before", "after", "remote", &config)?;
    assert_eq!(gen["generations"], remote["generations"]);
    assert!(!path("remote/docs/packs").exists());
    Ok(())
}

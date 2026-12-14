//! One fixed, explicit page size per generation, selected from a bounded
//! sample. The compact map omits redundant indices but never changes order.
use anyhow::Result;
use flate2::read::GzDecoder;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{BufRead, BufReader, Write},
    path::Path,
};

fn config() -> Value {
    json!({"docPageSize":8,"adaptiveDocPages":true,"docPageWorkers":1})
}
fn docs(count: usize, fields: usize) -> Vec<Value> {
    (0..count)
        .map(|i| {
            let mut row = json!({"id":format!("civic/{}é\"\n",i),
            "name":format!("{} Main",i),"house_number":i.to_string(),"street":"Main",
            "category":"address","type":"civic_address","city":"Montréal",
            "country":"CA","lat":45.5,"lon":-73.5});
            if fields > 0 {
                let random = (0..fields)
                    .map(|n| hex::encode(Sha256::digest(format!("seed {i} {n}"))))
                    .collect::<String>();
                row["details"] = json!({"description":random});
            }
            row
        })
        .collect()
}
fn save(file: &Path, rows: &[Value]) -> Result<()> {
    let mut out = File::create(file)?;
    for row in rows {
        writeln!(out, "{row}")?
    }
    Ok(())
}
fn ids(dir: &Path) -> Result<Vec<Value>> {
    let input = BufReader::new(GzDecoder::new(File::open(
        dir.join("docs/id-map.jsonl.gz"),
    )?));
    input
        .lines()
        .map(|line| Ok(serde_json::from_str(&line?)?))
        .collect()
}

#[test]
fn bounded_probe_selects_one_size_and_never_reorders() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = |s: &str| tmp.path().join(s);
    for (count, detail, size) in [
        (1, 0, 8),
        (127, 0, 8),
        (128, 0, 32),
        (135, 0, 32),
        (139, 2, 16),
        (131, 7, 8),
        (130, 48, 8),
    ] {
        let rows = docs(count, detail);
        save(&path("input"), &rows)?;
        let adaptive = path(&format!("adaptive-{count}"));
        let fixed = path(&format!("fixed-{count}"));
        let m = rf_search::build(&path("input"), &adaptive, &config())?;
        assert_eq!(m["id_map_format"], "rf-id-map-ordinal-v1");
        let pages = &m["docs"]["pages"];
        assert_eq!(pages["page_size"], size, "{count} rows");
        assert_eq!(pages["pointers"]["count"], count.div_ceil(size));
        let ids = ids(&adaptive)?;
        assert_eq!(ids.len(), count);
        for (id, row) in ids.iter().zip(rows) {
            assert_eq!(id, &row["id"]);
        }
        let baseline = rf_search::build(&path("input"), &fixed, &json!({"docPageSize":size}))?;
        assert_eq!(
            pages["pointers"]["count"],
            baseline["docs"]["pages"]["pointers"]["count"]
        );
        assert!(pages["fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x == "aliases"));
        assert!(!baseline["docs"]["pages"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x == "aliases"));
        assert!(baseline["id_map_format"].is_null());
    }
    Ok(())
}

#[test]
fn updates_resolve_live_ids_across_both_map_formats() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = |s: &str| tmp.path().join(s);
    let mut rows = docs(132, 0);
    save(&path("a"), &rows)?;
    let fixed = json!({"docPageSize":8});
    rf_search::build(&path("a"), &path("v0"), &fixed)?;
    assert_eq!(ids(&path("v0"))?[3], json!([rows[3]["id"], 3]));
    rows[3]["name"] = json!("First edit");
    rows[99]["name"] = json!("Second edit");
    save(&path("b"), &rows)?;
    let m = rf_search::update(&path("v0"), &path("a"), &path("b"), &path("v1"), &config())?;
    assert_eq!(m["generations"][0]["tombstones"], json!([3, 99]));
    assert!(m["generations"][0]["id_map_format"].is_null());
    assert_eq!(m["generations"][1]["id_map_format"], "rf-id-map-ordinal-v1");
    assert_eq!(
        ids(&path("v1/gen-0001"))?,
        [rows[3]["id"].clone(), rows[99]["id"].clone()]
    );
    rows[4]["name"] = json!("New edit");
    rows[99]["name"] = json!("Edit again");
    save(&path("c"), &rows)?;
    let m = rf_search::update(&path("v1"), &path("b"), &path("c"), &path("v2"), &config())?;
    assert_eq!(m["generations"][0]["tombstones"], json!([3, 4, 99]));
    assert_eq!(m["generations"][1]["tombstones"], json!([1]));
    assert_eq!(m["total"], 132);
    Ok(())
}

#[test]
fn adaptive_base_with_short_delta_preserves_both_layouts() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = |s: &str| tmp.path().join(s);
    let mut rows = docs(133, 0);
    save(&path("old"), &rows)?;
    let base = rf_search::build(&path("old"), &path("base"), &config())?;
    assert_eq!(base["docs"]["pages"]["page_size"], 32);
    rows[132]["name"] = json!("Moved");
    save(&path("new"), &rows)?;
    let m = rf_search::update(
        &path("base"),
        &path("old"),
        &path("new"),
        &path("out"),
        &config(),
    )?;
    assert_eq!(m["generations"][0]["tombstones"], json!([132]));
    let delta: Value =
        serde_json::from_reader(File::open(path("out/gen-0001/manifest.min.json"))?)?;
    assert_eq!(delta["docs"]["pages"]["page_size"], 8);
    assert_eq!(delta["id_map_format"], base["id_map_format"]);
    let mut capsules = config();
    capsules["overrides"] = json!({"geoCapsules":true});
    let raw = rf_search::build(&path("new"), &path("dense"), &capsules)?;
    assert!(raw["docs"]["pages"].is_null());
    assert!(raw["id_map_format"].is_null());
    assert_eq!(ids(&path("dense"))?[132], json!([rows[132]["id"], 132]));
    Ok(())
}

#[test]
fn adaptive_display_includes_alternate_names_and_legacy_output_does_not() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = |s: &str| tmp.path().join(s);
    let mut rows = docs(129, 0);
    rows[0]["aliases"] = json!(["Sainte-Marie", "Saint Mary", "圣玛丽"]);
    save(&path("input"), &rows)?;
    let old = rf_search::build(&path("input"), &path("fixed"), &json!({"docPageSize":8}))?;
    let adaptive = rf_search::build(&path("input"), &path("adaptive"), &config())?;
    assert!(old["initial_results"][0].get("aliases").is_none());
    assert_eq!(
        adaptive["initial_results"][0]["aliases"],
        rows[0]["aliases"]
    );
    assert!(adaptive["initial_results"][1].get("aliases").is_none());
    Ok(())
}

#[test]
fn civic_tail_hint_accounts_for_unrepresentative_osm_prefix() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = |s: &str| tmp.path().join(s);
    let mut rows = docs(128, 2);
    let mut tail = docs(384, 0);
    for row in &mut tail {
        row["id"] = json!(format!("tail/{}", row["id"].as_str().unwrap()));
    }
    rows.extend(tail);
    save(&path("input"), &rows)?;
    let mut cfg = config();
    cfg["docs"] = json!(rows.len());
    cfg["osmDocs"] = json!(128);
    let m = rf_search::build(&path("input"), &path("mostly-civic"), &cfg)?;
    assert_eq!(m["docs"]["pages"]["page_size"], 32);
    cfg["osmDocs"] = json!(400);
    let m = rf_search::build(&path("input"), &path("mixed"), &cfg)?;
    assert_eq!(m["docs"]["pages"]["page_size"], 16);
    Ok(())
}

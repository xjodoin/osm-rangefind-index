//! Public Rust reader integration, including the published generation after
//! a replacement. Fixtures exercise branch directories and compressed postings.
use anyhow::{Context, Result};
use flate2::read::GzDecoder;
use rangefind::{engine::Engine, transport::FileTransport};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufWriter, Write},
    path::Path,
    process::{Command, Stdio},
    rc::Rc,
};

fn write(path: &Path, docs: &[Value]) -> Result<()> {
    let mut out = BufWriter::new(fs::File::create_new(path)?);
    for doc in docs {
        writeln!(out, "{doc}")?;
    }
    out.flush()?;
    Ok(())
}
fn open(path: &Path) -> Result<Engine> {
    Engine::open_blocking(
        Rc::new(FileTransport::new()),
        &format!("{}/", path.display()),
        Default::default(),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}
fn call(reader: &Engine, method: &str, params: Value) -> Result<Value> {
    reader
        .call_blocking(method, params)
        .map_err(|e| anyhow::anyhow!("{method}: {e}"))
}

#[test]
fn search_and_update() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = |part: &str| tmp.path().join(part);
    let mut docs = vec![
        json!({"name":"Montréal","aliases":["Montreal"],"category":"place","type":"city","population":1500000}),
        json!({"name":"Café Rose","category":"amenity","type":"cafe","street":"Rue Barbier","house_number":"10","city":"Montréal","postcode":"H3S 4C4","address":"10 Rue Barbier","address_search":"10 rue Barbier Montreal"}),
    ];
    for i in 0..16500 {
        docs.push(json!({"name":format!("Demo {i}"),"type":if i%3==0 {"bakery"}else{"restaurant"},"category":"amenity"}));
    }
    for (i, row) in docs.iter_mut().enumerate() {
        let lat = 45.5 + i as f64 * 0.00001;
        row["id"] = json!(format!("node/{}", i + 1));
        row["search_name"] = row["name"].clone();
        row["lat"] = json!(lat);
        row["geo_lat"] = json!(lat);
        row["lon"] = json!(-73.5);
        row["geo_lon"] = json!(-73.5);
        if i < 40 {
            row["details"] = json!({"brand":format!("Brand {i}")});
        }
    }
    docs[4096]["details"] = json!({"brand":["Brand 39","Brand 0"]});
    for i in [0, 1002, 1003, 1004, 16501] {
        docs[i]["geometry"] = json!({"type":"Point","coordinates":[docs[i]["lon"],docs[i]["lat"]]});
    }
    write(&path("old"), &docs)?;
    rf_search::stats(
        &[("example".to_owned(), path("old"))],
        &path("scoring.json"),
    )?;
    let mut fresh = docs.clone();
    fresh[1]["name"] = json!("Bistro Bleu");
    fresh[1]["search_name"] = json!("Bistro Bleu");
    fresh.push(json!({"name":"Townsville","search_name":"Townsville","id":"node/new","category":"place","type":"city"}));
    write(&path("fresh"), &fresh)?;
    for (layout, mixed, compact, v2, upgrade, upgrade_v2) in [
        ("flat", false, false, false, false, false),
        ("mixed", true, false, false, false, false),
        ("upgrade", true, false, false, true, false),
        ("compact", true, true, false, true, false),
        ("upgrade-v2", true, true, false, true, true),
        ("v2", true, true, true, true, true),
    ] {
        let base = path(layout);
        let updated = path(&format!("updated-{layout}"));
        let mut config = json!({"meta":{"region":"example"},"scoringStats":path("scoring.json"),"overrides":{"geoLeafSize":32,"geoCapsules":!mixed}});
        if mixed {
            config["docPageSize"] = json!(8);
            config["adaptiveDocPages"] = json!(true);
            config["mixedDocPages"] = json!(true);
            config["numericDocDeltas"] = json!(true);
            config["osmDocs"] = json!(1003);
        }
        if v2 {
            rf_search::enable_rangefind_v2_search(&mut config);
        } else if compact {
            rf_search::enable_compact_search(&mut config);
        }
        let m = rf_search::build(&path("old"), &base, &config)?;
        if compact {
            assert_eq!(m["features"]["adaptivePostings"], true);
            assert_eq!(m["docs"]["pages"]["encoding"], "rfdocpagecols-v3");
            assert_eq!(m["docs"]["pages"]["compression"], "gzip-or-zstd-v2");
        }
        if v2 {
            assert_eq!(m["features"]["roaringBitmapsV3"], true);
            assert_eq!(m["features"]["docValueManifestV2"], true);
            let full_manifest: Value =
                serde_json::from_slice(&fs::read(base.join("manifest.json"))?)?;
            let sidecars = full_manifest["object_store"]["pack_table"]["docValueSidecars"]
                .as_array()
                .expect("docValueSidecars array");
            assert!(
                sidecars
                    .iter()
                    .all(|v| v.as_str().is_some_and(|s| !s.contains("checksums."))),
                "unexpected rfdvm-v1 checksum sidecar in pack_table: {sidecars:?}"
            );
            let dv_dir = base.join("doc-values");
            for entry in fs::read_dir(&dv_dir)? {
                let name = entry?.file_name().to_string_lossy().into_owned();
                assert!(
                    !name.starts_with("checksums."),
                    "unexpected rfdvm-v1 checksum sidecar: {name}"
                );
            }
        }
        assert_eq!(
            m["min_rangefind_version"].as_str(),
            if v2 {
                Some("2.0.1")
            } else if compact {
                Some("1.3.0")
            } else {
                None
            }
        );
        assert_eq!(m["meta"]["region"], "example");
        assert_eq!(m["geo"]["fields"]["location"]["levels"], 2);
        assert_eq!(m["features"]["geoCategoryCells"], true);
        assert_eq!(m["features"]["geoCapsules"], !mixed);
        let reader = open(&base)?;
        if mixed {
            assert_eq!(m["docs"]["pages"]["numeric_deltas"], "zigzag-i32-e7-v1");
            assert_eq!(m["id_map_format"], "rf-id-map-ordinal-v1");
            let selected = [0, 39, 40, 1002, 1003, 1004, 4096, 16501, 0];
            let rows = selected.map(|i| [i, 0]);
            let full = call(&reader, "hydrateRows", json!({"rows":rows}))?;
            let preview = call(
                &reader,
                "hydrateRows",
                json!({"rows":rows,"context":{"preview":true}}),
            )?;
            for (i, index) in selected.into_iter().enumerate() {
                for key in ["id", "lat", "lon", "geometry", "details"] {
                    assert_eq!(full[i][key], docs[index][key], "{index}/{key}");
                }
                assert_eq!(preview[i]["id"], docs[index]["id"]);
                assert!(preview[i]["geometry"].is_null() && preview[i]["details"].is_null());
                assert_eq!(
                    preview[i]["detailsPending"].as_bool().unwrap_or(false),
                    docs[index].get("details").is_some() || docs[index].get("geometry").is_some()
                );
            }
        }
        let search = |params| call(&reader, "search", params);
        let branded =
            search(json!({"q":"demo","filters":{"facets":{"brand":["Brand 39"]}},"size":10}))?;
        let mut indices = branded["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["index"].as_u64().unwrap())
            .collect::<Vec<_>>();
        indices.sort_unstable();
        assert_eq!(indices, [39, 4096]);
        let text = search(json!({"q":"cafe rose"}))?;
        assert_eq!(text["results"][0]["id"], "node/2");
        assert_eq!(text["results"][0]["postcode"], "H3S 4C4");
        let suggest = call(&reader, "suggest", json!({"q":"mon"}))?;
        let first = &suggest["suggestions"][0];
        assert_eq!(first.get("text").unwrap_or(&first["display"]), "Montreal");
        let addr = call(
            &reader,
            "searchAddressAuthority",
            json!({"q":"10 Rue Barbier"}),
        )?;
        assert_eq!(addr["results"][0]["id"], "node/2");
        let sorted = search(json!({"q":"","size":5,"sort":{"field":"population","order":"desc"}}))?;
        assert_eq!(sorted["results"][0]["name"], "Montréal");
        let nearby = search(
            json!({"q":"","geo":{"near":{"lat":45.5,"lon":-73.5},"sort":"distance"},"filters":{"facets":{"type":["restaurant"]}},"size":4}),
        )?;
        for (i, id) in ["node/4", "node/5", "node/7", "node/8"].iter().enumerate() {
            assert_eq!(nearby["results"][i]["id"], *id);
        }
        let osm = call(
            &reader,
            "osm.search",
            json!({"q":"cafe","lat":45.5,"lon":-73.5,"limit":3}),
        )?;
        assert_eq!(osm["results"][0]["id"], "node/2");
        if upgrade_v2 {
            rf_search::enable_rangefind_v2_search(&mut config);
        } else if upgrade {
            rf_search::enable_compact_search(&mut config);
        }
        rf_search::update(&base, &path("old"), &path("fresh"), &updated, &config)?;
        for file in ["manifest.min.json", "manifest.json"] {
            let manifest: Value = serde_json::from_slice(&fs::read(updated.join(file))?)?;
            assert_eq!(
                manifest["min_rangefind_version"].as_str(),
                if upgrade_v2 {
                    Some("2.0.1")
                } else if upgrade {
                    Some("1.3.0")
                } else {
                    None
                }
            );
        }
        let reader = open(&updated)?;
        let search = |q: &str| call(&reader, "search", json!({"q":q}));
        let changed = search("bistro bleu")?;
        assert_eq!(changed["results"][0]["id"], "node/2");
        assert_eq!(changed["results"][0]["generation"], 1);
        assert_eq!(search("townsville")?["results"][0]["id"], "node/new");
        assert_eq!(search("cafe rose")?["results"], json!([]));
    }
    Ok(())
}

#[test]
fn health_cli_and_native_search() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let output = dir.join("output");
    let kinds = [
        "pharmacy",
        "family_doctor",
        "specialist",
        "hospital",
        "clinic",
        "lab",
        "other",
    ];
    let mut input = Vec::new();
    for (i, lat) in [46., 45.5].into_iter().enumerate() {
        for kind in kinds {
            let row = json!({"id":format!("{kind}/{i}"),"type":kind,"lat":lat,"lon":-73.5,"name":"Établissement du Lac","aliases":["Lake Health","Lac"],"details":{"address":"12 rue d’Été, Montréal","sources":[format!("test/{i}")]}});
            writeln!(input, "{row}")?;
        }
    }
    let hash = |b: &[u8]| hex::encode(Sha256::digest(b));
    fs::write(dir.join("release"), "test\n")?;
    fs::write(
        dir.join("inputs.json"),
        json!({"fixture":hash(&input)}).to_string(),
    )?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_osm-indexer"))
        .env("PATH", "/no-executables")
        .arg("health")
        .arg(dir)
        .arg(&output)
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(&input)?;
    assert!(child.wait()?.success());
    let manifest: Value = serde_json::from_slice(&fs::read(output.join("manifest.json"))?)?;
    assert_eq!(manifest["inputs"]["fixture"], hash(&input));
    assert_eq!(
        manifest["partitions"].as_object().unwrap().len(),
        kinds.len()
    );
    for kind in kinds {
        let bytes = fs::read(output.join(format!("{kind}.json.gz")))?;
        assert_eq!(
            manifest["partitions"][kind],
            json!({"count":2,"sha256":hash(&bytes)})
        );
        let part: Value = serde_json::from_reader(GzDecoder::new(&bytes[..]))?;
        assert_eq!(part["type"], kind);
        assert_eq!(part["version"], 1);
        assert_eq!(
            part["postings"],
            json!({"eta":[0,1],"lac":[0,1],"lak":[0,1],"hea":[0,1],"rue":[0,1],"ete":[0,1],"mon":[0,1]})
        );
        // First query the actual compressed partition through the
        // directory API. Then exercise the same records as a search shard.
        let hits = rangefind::directory::search_resource_index(
            &part,
            "lake ete montreal",
            &json!({"lat":45.5,"lon":-73.5,"limit":1}),
        )
        .map_err(|e| anyhow::anyhow!("health directory query: {e}"))?;
        assert_eq!(hits.as_array().context("directory hits")?.len(), 1);
        assert_eq!(hits[0]["id"], format!("{kind}/1"));
        assert_eq!(hits[0]["details"]["sources"], json!(["test/1"]));
        let mut docs = part["rows"].as_array().context("health rows")?.clone();
        for row in &mut docs {
            assert_eq!(
                row["words"],
                " etablissement du lac lake health lac 12 rue d ete montreal"
            );
            row["search_name"] = row["words"].clone();
            row["geo_lat"] = row["lat"].clone();
            row["geo_lon"] = row["lon"].clone();
        }
        let src = dir.join(format!("{kind}.jsonl"));
        let shard = dir.join(kind);
        write(&src, &docs)?;
        rf_search::build(&src, &shard, &json!({}))?;
        let result = call(
            &open(&shard)?,
            "search",
            json!({"q":"lake ete montreal","geo":{"near":{"lat":45.5,"lon":-73.5},"sort":"distance"},"size":1}),
        )?;
        assert_eq!(result["results"][0]["id"], format!("{kind}/1"));
        assert_eq!(
            result["results"][0]["details"]["sources"],
            json!(["test/1"])
        );
    }
    Ok(())
}

#[test]
fn combined_accessibility_constraints_precede_the_nearest_limit() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("index");
    let source = tmp.path().join("cafes.jsonl");
    let mut docs = vec![];
    for i in 0..256 {
        let lat = 45.5 + i as f64 * 0.0001;
        let mut doc = json!({
            "id":format!("node/{i}"),"category":"amenity","type":"cafe",
            "name":format!("Café {i}"),"search_name":format!("Café {i}"),
            "lat":lat,"lon":-73.5,"geo_lat":lat,"geo_lon":-73.5
        });
        if i == 200 {
            doc["details"] = json!({"wheelchair":"yes","payment_contactless":"yes"});
        } else if i == 201 {
            doc["details"] = json!({"wheelchair":"designated","payment_contactless":"yes"});
        } else if i == 202 {
            doc["details"] = json!({"wheelchair":["yes","designated","yes"],"payment_cards":"yes"});
        } else if i % 2 == 0 {
            doc["details"] = json!({"wheelchair":"yes","payment_cards":"yes"});
        } else {
            doc["details"] = json!({"wheelchair":"limited","payment_contactless":"yes"});
        }
        if matches!(i, 1 | 2 | 200 | 201) {
            doc["details"]["takeaway"] = json!("yes");
        }
        if matches!(i, 3 | 4 | 200 | 201) {
            doc["details"]["internet_access"] = json!("wlan");
        }
        docs.push(doc);
    }
    write(&source, &docs)?;
    let mut m = rf_search::build(
        &source,
        &dir,
        &json!({"docPageSize":8,"adaptiveDocPages":true,"mixedDocPages":true,"overrides":{"geoLeafSize":32}}),
    )?;
    let location = &m["geo"]["fields"]["location"];
    assert_eq!(location["leaf_size"], 32);
    assert_eq!(location["access"]["rows"], 256);
    assert_eq!(location["service"]["rows"], 4);
    assert_eq!(location["amenity"]["rows"], 4);
    assert_eq!(
        location["access"]["root_hash"],
        location["directory"]["content_hash"]
    );
    let access = dir.join(location["access"]["file"].as_str().context("access file")?);
    let file = m["lazy_manifests"]["filter_bitmaps"]
        .as_str()
        .context("bitmap directory")?;
    let meta: Value = serde_json::from_reader(GzDecoder::new(fs::File::open(dir.join(file))?))?;
    assert_eq!(
        meta["fields"]["wheelchair"]["values"]
            .as_object()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        meta["fields"]["payment_contactless"]["values"]["1"]["count"],
        129
    );
    // Retain both codes for node/202 and count its repeated value once.
    assert_eq!(meta["fields"]["wheelchair"]["values"]["1"]["count"], 128);
    assert_eq!(meta["fields"]["wheelchair"]["values"]["3"]["count"], 2);
    let query = json!({"q":"wheelchair-accessible cafe with contactless","near":{"lat":45.5,"lon":-73.5},"size":18});
    let run = || -> Result<Vec<Value>> {
        let transport = Rc::new(FileTransport::new());
        let reader = Engine::open_blocking(
            transport.clone(),
            &format!("{}/", dir.display()),
            Default::default(),
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        let response = call(&reader, "osm.search", query.clone())?;
        eprintln!("Combined constraint reads {:?}", transport.stats());
        let designated = call(
            &reader,
            "search",
            json!({"q":"","geo":{"near":{"lat":45.5,"lon":-73.5},"sort":"distance"},
                "filters":{"facets":{"wheelchair":["designated"]}},"size":10}),
        )?;
        let ids: Vec<_> = designated["results"]
            .as_array()
            .context("missing designated hits")?
            .iter()
            .map(|hit| hit["id"].clone())
            .collect();
        assert_eq!(ids, [json!("node/201"), json!("node/202")]);
        let combined = call(
            &reader,
            "search",
            json!({
                "q":"","size":10,"geo":{"near":{"lat":45.5,"lon":-73.5},"sort":"distance"},
                "filters":{"facets":{"type":["cafe"],"wheelchair":["yes","designated"],
                "internet_access":["wlan"],"takeaway":["yes"]}}
            }),
        )?;
        let ids: Vec<_> = combined["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].clone())
            .collect();
        assert_eq!(ids, [json!("node/200"), json!("node/201")]);
        Ok(response["results"]
            .as_array()
            .context("missing hits")?
            .clone())
    };
    let hits = run()?;
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["id"], "node/200");
    assert_eq!(hits[1]["id"], "node/201");
    m["lazy_manifests"]["filter_bitmaps"] = Value::Null;
    fs::write(dir.join("manifest.min.json"), serde_json::to_vec(&m)?)?;
    assert_eq!(hits, run()?);
    // Cold readers must fall back to the columns if this optional object
    // was damaged in transit, removed, or belongs to a previous geo root.
    let valid = fs::read(&access)?;
    fs::write(&access, vec![0; valid.len()])?;
    assert_eq!(hits, run()?);
    fs::remove_file(&access)?;
    assert_eq!(hits, run()?);
    fs::write(&access, valid)?;
    m["geo"]["fields"]["location"]["access"]["root_hash"] = json!("obsolete");
    fs::write(dir.join("manifest.min.json"), serde_json::to_vec(&m)?)?;
    assert_eq!(hits, run()?);
    m["geo"]["fields"]["location"]
        .as_object_mut()
        .unwrap()
        .remove("access");
    fs::write(dir.join("manifest.min.json"), serde_json::to_vec(&m)?)?;
    assert_eq!(hits, run()?);
    Ok(())
}

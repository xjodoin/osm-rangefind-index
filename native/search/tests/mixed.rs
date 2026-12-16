use anyhow::Result;
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::Write,
    path::Path,
};

fn build(dir: &Path, osm: usize, total: usize, rich: bool) -> Result<Value> {
    fs::create_dir_all(dir)?;
    let input = dir.join("input");
    let mut file = File::create(&input)?;
    for i in 0..total {
        let mut doc = json!({
            "id":format!("row/{i}"),"name":format!("{i} Main"),"street":"Main",
            "type":if i<osm{"building"}else{"civic_address"},
            "house_number":i.to_string(),"country":"CA","city":"Gatineau",
            "lat":45.4,"lon":-75.7
        });
        if rich && i % 3 == 0 {
            doc["details"] = json!({"level":i,"brand":"Demo"});
        }
        if rich && i % 11 == 0 {
            doc["geometry"] = json!({"type":"Point","coordinates":[-75.7,45.4]});
        }
        writeln!(file, "{doc}")?;
    }
    drop(file);
    rf_search::build(
        &input,
        &dir.join("out"),
        &json!({"docPageSize":8,"adaptiveDocPages":true,
        "mixedDocPages":true,"osmDocs":osm,"docs":total,"docPageWorkers":1}),
    )
}

#[test]
fn independent_sparse_columns_and_partial_boundary_pages() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let m = build(tmp.path(), 133, 300, true)?;
    let pages = &m["docs"]["pages"];
    assert_eq!(
        pages["segments"],
        json!([
            {"start":0,"page_start":0,"page_size":16},
            {"start":133,"page_start":9,"page_size":32}
        ])
    );
    assert_eq!(pages["pointers"]["count"], 15);
    let primary = pages["fields"].as_array().unwrap();
    assert!(primary.contains(&json!("_extra")));
    assert!(primary.contains(&json!("aliases")));
    assert!(!primary.contains(&json!("details")));
    assert!(!primary.contains(&json!("geometry")));
    let extra = &m["docs"]["extras"];
    let n = (0..300).filter(|i| i % 3 == 0 || i % 11 == 0).count();
    assert_eq!(extra["total"], n);
    assert_eq!(extra["fields"], json!(["details", "geometry"]));
    assert_eq!(extra["page_size"], 32);
    assert_eq!(extra["pointers"]["count"], n.div_ceil(32));
    assert_eq!(extra["packs_path"], "docs/extra-packs/");
    let out = tmp.path().join("out");
    let full: Value = serde_json::from_reader(File::open(out.join("manifest.json"))?)?;
    assert_eq!(
        full["object_store"]["pack_table"]["docExtras"],
        extra["pointers"]["pack_table"]
    );
    let pointer = out.join(extra["pointers"]["file"].as_str().unwrap());
    let raw = fs::read(&pointer)?;
    assert_eq!(&raw[..4], b"RFPG");
    assert!(!out.join("_build/extra-pointers").exists());
    assert!(!out.join("docs/packs").exists());
    // A pruned extra pointer must also invalidate local generation reuse.
    fs::remove_file(pointer)?;
    let input = tmp.path().join("input");
    let repaired = tmp.path().join("repaired");
    let fresh = rf_search::update(
        &out,
        &input,
        &input,
        &repaired,
        &json!({"docPageSize":8,
        "adaptiveDocPages":true,"mixedDocPages":true,"osmDocs":133}),
    )?;
    assert!(repaired
        .join(
            fresh["docs"]["extras"]["pointers"]["file"]
                .as_str()
                .unwrap()
        )
        .is_file());
    Ok(())
}

#[test]
fn absent_extras_and_tiny_segments_do_not_create_empty_packs() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for (osm, total, size, count) in [
        (0, 65, 32, 3),
        (1, 2, 8, 2),
        (127, 128, 8, 17),
        (128, 129, 16, 9),
        (128, 128, 16, 8),
        (9, 9, 8, 2),
    ] {
        let dir = tmp.path().join(format!("{osm}-{total}"));
        let m = build(&dir, osm, total, false)?;
        let pages = &m["docs"]["pages"];
        assert_eq!(pages["page_size"], size);
        assert_eq!(pages["pointers"]["count"], count);
        assert_eq!(pages["segments"].is_array(), osm > 0 && osm < total);
        assert!(m["docs"].get("extras").is_none());
        assert!(!dir.join("out/docs/extra-packs").exists());
        assert!(!dir.join("out/docs/extra-pages").exists());
    }
    Ok(())
}

#[test]
fn spatial_capsules_keep_the_original_dense_layout() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let input = tmp.path().join("mixed-input");
    fs::write(
        &input,
        concat!(
            r#"{"id":"node/1","name":"First","geo_lat":43.2,"geo_lon":2.1,"details":{"level":0}}"#,
            "\n",
            r#"{"id":"node/2","name":"Second","geo_lat":43.3,"geo_lon":2.2,"details":{"level":1}}"#,
            "\n"
        ),
    )?;
    let output = tmp.path().join("out");
    let m = rf_search::build(
        &input,
        &output,
        &json!({
            "docPageSize":8,"adaptiveDocPages":true,"mixedDocPages":true,"osmDocs":1,
            "overrides":{"geoCapsules":true}
        }),
    )?;
    assert!(m["docs"]["pointers"].is_object());
    assert!(m["docs"].get("pages").is_none());
    assert!(m["docs"].get("extras").is_none());
    assert_eq!(m["features"]["geoCapsules"], true);
    assert!(!output.join("docs/extra-packs").exists());
    Ok(())
}

#[test]
fn numeric_marker_only_on_opted_in_mixed_primary_pages() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let input = tmp.path().join("input");
    let mut file = File::create(&input)?;
    for i in 0..171 {
        writeln!(
            file,
            "{}",
            json!({"id":format!("row/{i}"),"name":"Somewhere","lat":45.1234567,
            "lon":-75.7654321,"population":i,"details":{"brand":"Demo"}})
        )?;
    }
    drop(file);
    for (name, mixed, deltas) in [
        ("legacy", false, true),
        ("plain", true, false),
        ("numeric", true, true),
    ] {
        let m = rf_search::build(
            &input,
            &tmp.path().join(name),
            &json!({
                "docPageSize":8,"adaptiveDocPages":true,"mixedDocPages":mixed,
                "numericDocDeltas":deltas,"osmDocs":102
            }),
        )?;
        let docs = &m["docs"];
        assert_eq!(
            docs["pages"]["numeric_deltas"].as_str(),
            (mixed && deltas).then_some("zigzag-i32-e7-v1")
        );
        assert!(docs["extras"]["numeric_deltas"].is_null());
        if mixed {
            assert_eq!(docs["pages"]["pointers"]["count"], 16);
        }
    }
    let rollback = rf_search::update(
        &tmp.path().join("numeric"),
        &input,
        &input,
        &tmp.path().join("rollback"),
        &json!({"docPageSize":8,"adaptiveDocPages":true,"mixedDocPages":true,"osmDocs":102}),
    )?;
    assert!(rollback["docs"]["pages"]["numeric_deltas"].is_null());
    assert!(rollback["docs"]["pages"]["pointers"].is_object());
    Ok(())
}

#[test]
fn address_encoding_is_primary_only_and_rollback_rebuilds() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let input = tmp.path().join("input");
    let mut rows = File::create(&input)?;
    for i in 0..157 {
        let number = format!("0{i}B");
        let title = format!("{number} Rue Noël, Québec, CA");
        let row = json!({"id":format!("node/{i}"),"name":title,"address":title,
            "street":"Rue Noël","house_number":number,"city":"Québec","country":"CA",
            "lat":45.0,"lon":-71.0,"details":{"access":"yes"}});
        writeln!(rows, "{row}")?;
    }
    drop(rows);
    let mut config = json!({"docPageSize":8,"adaptiveDocPages":true,
        "mixedDocPages":true,"numericDocDeltas":true,"addressPagesV2":true,"osmDocs":19});
    let v2 = tmp.path().join("v2");
    let m = rf_search::build(&input, &v2, &config)?;
    assert_eq!(m["docs"]["pages"]["encoding"], "rfdocpagecols-v2");
    assert_eq!(m["docs"]["extras"]["encoding"], "rfdocpagecols-v1");
    config["addressPagesV2"] = json!(false);
    let old = rf_search::update(&v2, &input, &input, &tmp.path().join("rollback"), &config)?;
    assert_eq!(old["docs"]["pages"]["encoding"], "rfdocpagecols-v1");
    assert!(old["generations"].is_null());
    Ok(())
}

#[test]
fn dictionary_and_sparse_facets_are_opt_in_and_rollback_rebuilds() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let input = tmp.path().join("input");
    let mut rows = File::create(&input)?;
    for i in 0..2000 {
        let row = json!({"id":format!("node/{i}"),"name":"Cafe","category":"amenity",
            "type":if i%991==0 {"cafe"} else {"shop"}, "lat":45.0,"lon":-71.0});
        writeln!(rows, "{row}")?;
    }
    drop(rows);
    let config = json!({"docPageSize":8,"adaptiveDocPages":true,"mixedDocPages":true,"numericDocDeltas":true,"osmDocs":2000});
    let mut new = config.clone();
    new["zstdPagesV2"] = json!(true);
    new["adaptiveBitmapsV2"] = json!(true);
    let v2 = tmp.path().join("v2");
    let m = rf_search::build(&input, &v2, &new)?;
    assert_eq!(m["docs"]["pages"]["compression"], "gzip-or-zstd-v2");
    let expected = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(include_bytes!(
        "../src/rfpc-v2.dict"
    )));
    assert_eq!(m["docs"]["pages"]["dictionary"], &expected[..24]);
    assert_eq!(m["features"]["adaptiveBitmapsV2"], true);
    let old = rf_search::update(&v2, &input, &input, &tmp.path().join("rollback"), &config)?;
    assert_eq!(old["docs"]["pages"]["compression"], "gzip-member");
    assert!(old["features"]["adaptiveBitmapsV2"].is_null());
    assert!(old["generations"].is_null());
    Ok(())
}

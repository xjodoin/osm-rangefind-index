//! Controlled full rebuild. Count bytes potentially sent by sync_search,
//! including both root manifests and excluding private build inputs.
use anyhow::{ensure, Result};
use flate2::read::MultiGzDecoder;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
};

fn inventory(root: &Path) -> Result<HashMap<PathBuf, u64>> {
    let mut files = HashMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_dir() {
                if !path.ends_with("_build") {
                    dirs.push(path);
                }
            } else if !path.ends_with("docs/id-map.jsonl.gz") {
                files.insert(path.strip_prefix(root)?.to_owned(), path.metadata()?.len());
            }
        }
    }
    Ok(files)
}

#[test]
#[ignore = "set RF_EDIT_CORPUS to a gzip JSONL corpus and RF_OSM_DOCS to the OSM count"]
fn search_edit_bytes() -> Result<()> {
    let source = PathBuf::from(std::env::var("RF_EDIT_CORPUS")?);
    let count = std::env::var("RF_OSM_DOCS")?.parse::<u32>()?;
    let stage = tempfile::tempdir()?;
    let edit = stage.path().join("edit.jsonl");
    let mut input = BufReader::new(MultiGzDecoder::new(File::open(&source)?));
    let mut output = BufWriter::new(File::create(&edit)?);
    for i in 0.. {
        let mut row = String::new();
        ensure!(input.read_line(&mut row)? != 0, "no suitable named record");
        if i > 100 {
            let mut doc: Value = serde_json::from_str(&row)?;
            if let Some(name) = doc["search_name"].as_str().filter(|s| !s.is_empty()) {
                doc["search_name"] = json!(format!("{name}x"));
                writeln!(output, "{doc}")?;
                println!("Edited search_name at ordinal {i}");
                break;
            }
        }
        output.write_all(row.as_bytes())?;
    }
    io::copy(&mut input, &mut output)?;
    output.flush()?;
    drop(output);
    for enabled in [false, true] {
        let config = json!({"meta":{"region":"example"},"docPageSize":8,"mixedDocPages":true,
            "adaptiveDocPages":true,"numericDocDeltas":true,"osmDocs":count,
            "contentDefinedPacks":enabled});
        let mut previous = HashMap::new();
        for path in [&source, &edit] {
            let dir = tempfile::tempdir()?;
            let manifest = rf_search::build(path, dir.path(), &config)?;
            let full: Value = serde_json::from_slice(&fs::read(dir.path().join("manifest.json"))?)?;
            assert_eq!(
                manifest["object_store"]["pack_table"]["postingBlocks"],
                full["object_store"]["pack_table"]["postingBlocks"]
            );
            let files = inventory(dir.path())?;
            let total = files.values().sum::<u64>();
            let changed: u64 = files
                .iter()
                .filter(|(k, _)| {
                    k.ends_with("manifest.json")
                        || k.ends_with("manifest.min.json")
                        || !previous.contains_key(*k)
                })
                .map(|(_, size)| size)
                .sum();
            println!(
                "contentDefinedPacks={enabled} objects={} total={total} changed={changed}",
                files.len()
            );
            previous = files;
        }
    }
    Ok(())
}

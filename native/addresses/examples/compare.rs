//! Read a small offline fixture without touching the production work directory.
//! Usage: cargo run --release --example compare -- <fixture> <work>
use anyhow::{Context, Result};
use serde_json::Value;
use std::{fs, path::PathBuf, time::Instant};
fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let fixture = PathBuf::from(args.next().context(
        "Missing directory containing address-sources.json, regions.json and osm.jsonl.gz",
    )?);
    let work = PathBuf::from(args.next().context("Missing isolated work directory")?);
    fs::create_dir_all(&work)?;
    let load = |file: &str| -> Result<Value> {
        Ok(serde_json::from_slice(&fs::read(fixture.join(file))?)?)
    };
    let regions = load("regions.json")?;
    let regions = regions["regions"].as_array().context("Missing regions")?;
    let sources = load("address-sources.json")?;
    let start = Instant::now();
    let prepared = rf_addresses::prepare(&work, &sources, regions)?;
    let partition_ms = start.elapsed().as_millis();
    let region = regions.first().context("Empty region list")?;
    let start = Instant::now();
    let result = rf_addresses::enrich(
        &fixture.join("osm.jsonl.gz"),
        &work.join("enriched.jsonl.gz"),
        region,
        &prepared,
    )?;
    println!(
        "{}",
        serde_json::json!({"partitionMs":partition_ms,"enrichmentMs":start.elapsed().as_millis(),"meta":result})
    );
    Ok(())
}

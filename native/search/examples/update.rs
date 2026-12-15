use anyhow::{Context, Result};
use serde_json::json;
use std::{env, path::PathBuf};
fn main() -> Result<()> {
    let mut args = env::args_os().skip(1).map(PathBuf::from);
    let prior = args.next().context("prior shard directory")?;
    let old = args.next().context("prior corpus")?;
    let fresh = args.next().context("fresh corpus")?;
    let output = args.next().context("new shard directory")?;
    let stats = args.next().context("scoring stats")?;
    let mut config = json!({"meta":{"region":"example"},"scoringStats":stats});
    if let Some(size) = env::var_os("RF_DOC_PAGE_SIZE") {
        config["docPageSize"] = json!(size.to_string_lossy().parse::<usize>()?);
    }
    if let Ok(mode) = env::var("RF_ADAPTIVE_DOC_PAGES") {
        config["adaptiveDocPages"] = json!(mode.parse::<bool>()?);
    }
    if let Ok(mode) = env::var("RF_MIXED_DOC_PAGES") {
        config["mixedDocPages"] = json!(mode.parse::<bool>()?);
    }
    if let Ok(mode) = env::var("RF_NUMERIC_DOC_DELTAS") {
        config["numericDocDeltas"] = json!(mode.parse::<bool>()?);
    }
    if let Ok(count) = env::var("RF_OSM_DOCS") {
        config["osmDocs"] = json!(count.parse::<u32>()?);
    }
    let m = rf_search::update(&prior, &old, &fresh, &output, &config)?;
    println!(
        "{} documents, {} generations",
        m["total"],
        m["generations"].as_array().map_or(1, Vec::len)
    );
    Ok(())
}

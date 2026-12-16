use anyhow::{Context, Result};
use serde_json::json;
use std::{env, path::PathBuf};

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let input = PathBuf::from(args.next().context("missing corpus path")?);
    let output = PathBuf::from(args.next().context("missing output directory")?);
    let mut config = json!({"meta":{"region":"example"}});
    if let Some(stats) = env::var_os("RF_SCORING_STATS") {
        config["scoringStats"] = json!(PathBuf::from(stats));
    } else if let Some(stats) = args.next() {
        let path = PathBuf::from(stats);
        rf_search::stats(&[("example".into(), input.clone())], &path)?;
        config["scoringStats"] = json!(path.join("scoring-stats.json"));
    }
    if let Some(leaf) = args.next() {
        config["overrides"] = json!({"geoLeafSize":leaf.to_string_lossy().parse::<u64>()?});
    }
    if let Some(capsules) = args.next() {
        config["overrides"]["geoCapsules"] = json!(capsules.to_string_lossy().parse::<bool>()?);
    }
    if let Some(size) = args.next().or_else(|| env::var_os("RF_DOC_PAGE_SIZE")) {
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
    if let Ok(list) = env::var("RF_V2") {
        for flag in list.split(',').filter(|s| !s.is_empty()) {
            anyhow::ensure!(
                matches!(
                    flag,
                    "adaptivePostings"
                        | "contentDefinedPacks"
                        | "streetPagesV3"
                        | "adaptiveBitmapsV2"
                        | "zstdPagesV2"
                        | "addressPagesV2"
                        | "spatialPagesV2"
                ),
                "unknown flag {flag}"
            );
            config[flag] = json!(true);
        }
    }
    let manifest = rf_search::build(&input, &output, &config)?;
    println!(
        "{} documents, {} terms, {} postings",
        manifest["total"], manifest["stats"]["terms"], manifest["stats"]["postings"]
    );
    Ok(())
}

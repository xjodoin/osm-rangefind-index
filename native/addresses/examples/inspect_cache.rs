//! Recompute cache identities from a metadata-only inventory on standard input.
use anyhow::{ensure, Result};
fn main() -> Result<()> {
    let input = serde_json::from_reader(std::io::stdin().lock())?;
    let report = rf_addresses::inspect_cache(&input)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    ensure!(
        report
            .as_object()
            .is_some_and(|map| !map.is_empty() && map.values().all(|r| r["reusable"] == true)),
        "One or more address partitions could not be verified"
    );
    Ok(())
}

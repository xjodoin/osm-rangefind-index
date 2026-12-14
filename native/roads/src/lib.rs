//! Native OSM road extraction and range-addressable routing graph builder.
use anyhow::{ensure, Result};
use serde_json::Value;
use std::path::Path;
mod centre;
mod encode;
mod extract;
mod overlay;
mod profile;
mod turns;

/// Valid source, but no connected network for the selected travel mode.
/// Callers can skip that catalog entry without suppressing input or I/O errors.
#[derive(Debug)]
pub struct NoNetwork;

impl std::fmt::Display for NoNetwork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "No connected road network for this profile")
    }
}

impl std::error::Error for NoNetwork {}

/// Write one complete packed graph into a caller-managed staging directory.
pub fn build(pbf: &Path, output: &Path, profile: &str, config: &Value) -> Result<Value> {
    ensure!(
        matches!(profile, "car" | "bike" | "foot"),
        "Unknown road profile {profile}"
    );
    let graph = extract::extract(pbf, profile, config)?;
    if graph.nodes.len() < 2 || graph.edges.is_empty() {
        return Err(NoNetwork.into());
    }
    encode::write(output, graph, profile, config, pbf.metadata()?.len())
}

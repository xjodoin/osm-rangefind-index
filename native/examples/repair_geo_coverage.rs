//! Produce a new *local* root candidate using immutable geo category-cell
//! directories and their all-documents routes. Never writes to the origin.
//!
//! Run against a snapshot of the root manifest and its pinned children.
//! A local mirror of the HTTPS origin works as `--base` as well.
//!
//! ```sh
//! cargo run --release --example repair_geo_coverage -- \
//!   --input root.json --output candidate.json \
//!   --base https://osm.rangefind.dev/ --regions alberta,quebec
//! ```
//!
//! Each selected shard must have one immutable generation with a complete
//! zoom-15 category index. The command fails before creating the output on
//! any missing, unpinned, inconsistent or corrupt input. A candidate only
//! applies to the given snapshot. Recompute it after any manifest change.
#[path = "../src/coverage.rs"]
mod coverage;
use anyhow::Result;
use clap::Parser;
use std::{
    fs::{self, File},
    path::PathBuf,
};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    input: PathBuf,
    #[arg(long)]
    output: PathBuf,
    /// Origin HTTPS URL or directory containing the same immutable objects.
    #[arg(long)]
    base: String,
    #[arg(long, value_delimiter = ',', required = true)]
    regions: Vec<String>,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let mut root = serde_json::from_slice(&fs::read(args.input)?)?;
    coverage::update(&mut root, &args.base, args.regions)?;
    serde_json::to_writer(File::create_new(args.output)?, &root)?;
    Ok(())
}

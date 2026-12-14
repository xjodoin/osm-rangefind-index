fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    anyhow::ensure!(
        args.len() >= 4,
        "usage: build_roads input.osm.pbf output profile [options-json]"
    );
    let config = serde_json::from_str(args.get(4).map(String::as_str).unwrap_or("{}"))?;
    println!(
        "{}",
        rf_roads::build(args[1].as_ref(), args[2].as_ref(), &args[3], &config)?
    );
    Ok(())
}

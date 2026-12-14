fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    anyhow::ensure!(
        args.len() >= 4,
        "usage: build_roads input.osm.pbf output car|bike|foot|all|all-direct [options-json]"
    );
    let config = serde_json::from_str(args.get(4).map(String::as_str).unwrap_or("{}"))?;
    let output = std::path::Path::new(&args[2]);
    if matches!(args[3].as_str(), "all" | "all-direct") {
        std::fs::create_dir_all(output)?;
        let pending = if args[3] == "all" { 3 } else { 1 };
        let mut source = rf_roads::Source::new(args[1].as_ref(), output, pending)?;
        for profile in ["car", "bike", "foot"] {
            println!("{}", source.build(&output.join(profile), profile, &config)?);
        }
        eprintln!("Shared scratch bytes: {}", source.scratch_bytes());
    } else {
        println!(
            "{}",
            rf_roads::build(args[1].as_ref(), output, &args[3], &config)?
        );
    }
    Ok(())
}

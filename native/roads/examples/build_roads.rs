use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn main() -> anyhow::Result<()> {
    let args: Vec<_> = env::args().collect();
    anyhow::ensure!(
        args.len() >= 4,
        "usage: build_roads input.osm.pbf output car|bike|foot|all|all-direct|shared [options-json]"
    );
    let config = serde_json::from_str(args.get(4).map(String::as_str).unwrap_or("{}"))?;
    let output = Path::new(&args[2]);
    if args[3] == "shared" {
        println!(
            "{}",
            rf_roads::build_shared(args[1].as_ref(), output, &config)?
        );
        return Ok(());
    }
    let all = matches!(args[3].as_str(), "all" | "all-direct");
    let profiles: &[&str] = if all {
        &["car", "bike", "foot"]
    } else {
        &[&args[3]]
    };
    let pending = if args[3] == "all" { profiles.len() } else { 1 };
    let cache = env::var_os("ROAD_CACHE_DIR").map(PathBuf::from);
    let scratch = cache.as_deref().unwrap_or(output);
    if all || cache.is_some() {
        fs::create_dir_all(scratch)?;
    }
    let mut source = rf_roads::Source::new(args[1].as_ref(), scratch, pending)?;
    if cache.is_some() {
        source = source.with_partition_cache();
    }
    for profile in profiles {
        let dir = if all {
            output.join(profile)
        } else {
            output.to_owned()
        };
        println!("{}", source.build(&dir, profile, &config)?);
        if cache.is_some() {
            eprintln!("{profile} {:?}", source.partition_stats());
        }
    }
    if all {
        eprintln!("Shared scratch bytes: {}", source.scratch_bytes());
    }
    Ok(())
}

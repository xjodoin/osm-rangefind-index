// Changing the compressor can change the bytes of a valid gzip member.
// Keep compressed-member cache hits identical to a clean build.
use std::{env, fs, path::PathBuf};
fn main() {
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    for dir in root.ancestors() {
        let path = dir.join("Cargo.lock");
        if let Ok(lock) = fs::read_to_string(&path) {
            println!("cargo:rerun-if-changed={}", path.display());
            let versions: Vec<_> = lock
                .split("[[package]]")
                .filter(|pkg| {
                    pkg.contains("name = \"libdeflater\"")
                        || pkg.contains("name = \"libdeflate-sys\"")
                })
                .filter_map(|pkg| pkg.lines().find(|line| line.starts_with("checksum = ")))
                .collect();
            if versions.len() == 2 {
                println!(
                    "cargo:rustc-env=RF_ROADS_GZIP_CODEC={}-{}",
                    env::var("TARGET").unwrap(),
                    versions.join("-")
                );
            }
            break;
        }
    }
}

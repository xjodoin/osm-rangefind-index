//! Standalone OSM indexer and R2 maintenance commands.
use anyhow::{ensure, Context, Result};
use chrono::{Local, SecondsFormat, Utc};
use clap::Parser;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{BufReader, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
mod canada;
mod coverage;
mod documents;
mod extract;
mod gc;
mod geometry;
mod health;
mod pipeline;
mod routing;
mod store;
mod tags;
static STOP: AtomicBool = AtomicBool::new(false);
fn running() -> Result<()> {
    ensure!(!STOP.load(Ordering::Relaxed), "interrupted at a checkpoint");
    Ok(())
}
fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn hash(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(bytes))
}
fn digest(value: &Value) -> String {
    hash(serde_json::to_vec(value).expect("JSON value"))
}
fn read(path: &Path) -> Result<Value> {
    serde_json::from_reader(BufReader::new(
        File::open(path).with_context(|| format!("opening {}", path.display()))?,
    ))
    .with_context(|| format!("invalid JSON in {}", path.display()))
}
fn load(path: &Path, default: Value) -> Result<Value> {
    if path.try_exists()? {
        read(path)
    } else {
        Ok(default)
    }
}
fn bytes(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().context("missing parent")?;
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}
fn save(path: &Path, value: &Value) -> Result<()> {
    bytes(path, &serde_json::to_vec(value)?)
}
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}
fn id(region: &Value) -> &str {
    region["id"].as_str().expect("validated region")
}

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Build and publish the complete OSM search and routing index in Rust"
)]
struct Options {
    #[arg(long, default_value = "regions.json")]
    config: PathBuf,
    #[arg(long, default_value = "work")]
    work: PathBuf,
    #[arg(
        long,
        env = "ADDRESS_SOURCES_CONFIG",
        default_value = "address-sources.json"
    )]
    address_sources: PathBuf,
    #[arg(long, value_delimiter = ',')]
    regions: Vec<String>,
    /// Maximum concurrent region builds. Values above one enable adaptive pooling on Linux.
    #[arg(long, env = "INDEX_REGION_WORKERS", default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=8))]
    region_workers: u32,
    /// Parallel region downloads (defaults to acquisitionConcurrency).
    #[arg(long, env = "INDEX_DOWNLOAD_WORKERS", value_parser = clap::value_parser!(u32).range(1..=8))]
    download_workers: Option<u32>,
    #[arg(long, default_value_t = 0.)]
    max_hours: f64,
    #[arg(long)]
    deadline: Option<String>,
    #[arg(long)]
    no_upload: bool,
    #[arg(long)]
    force_stats: bool,
    #[arg(long)]
    status: bool,
    /// Check root coverage. With --regions also probe staged shards read-only.
    #[arg(long)]
    check_store: bool,
    #[command(subcommand)]
    command: Option<Command>,
    #[arg(long)]
    keep_artifacts: bool,
    #[arg(long)]
    finalize_only: bool,
    #[arg(long)]
    partial: bool,
    #[arg(long)]
    no_text_routing: bool,
    #[arg(long)]
    no_suggest_routing: bool,
    #[arg(long)]
    no_category_lexicon: bool,
    #[arg(long)]
    no_road_indexes: bool,
    #[arg(long)]
    roads_only: bool,
    /// Use frozen address providers without contacting upstream.
    #[arg(long)]
    reuse_cached: bool,
    /// Extract a single local PBF and exit. Output must not exist.
    #[arg(long, requires = "output")]
    extract: Option<PathBuf>,
    #[arg(long, requires = "extract")]
    output: Option<PathBuf>,
    /// Only remove local generated artifacts after verified publication.
    #[arg(long)]
    prune: bool,
}
#[derive(clap::Subcommand, Debug)]
enum Command {
    /// Recompute spatial routing bounds from all-points indexes under the launcher lock.
    RepairCoverage {
        #[arg(long)]
        base: String,
        #[arg(long, value_delimiter = ',', required = true)]
        regions: Vec<String>,
        #[arg(long)]
        upload: bool,
    },
    /// Reconcile public status for an existing worker without taking the builder lock.
    SyncStatus {
        #[arg(long)]
        pid: u32,
        #[arg(long)]
        page: bool,
    },
    /// Encode the healthcare collector's JSON lines in a private staging directory.
    Health { inputs: PathBuf, output: PathBuf },
    /// Rebuild category aliases from retained native shard vocabularies.
    Lexicon {
        #[arg(long)]
        upload: bool,
        #[arg(long, value_delimiter = ',')]
        regions: Vec<String>,
    },
    /// Scan unused R2 objects. Deletion requires two scans and at least seven days.
    Gc {
        #[arg(long)]
        apply: bool,
        #[arg(long, default_value_t = 7)]
        grace_days: u64,
        #[arg(long, default_value = "work/r2-gc-state.json")]
        state: PathBuf,
        #[arg(long, default_value = "work/r2-gc-last-report.json")]
        report: PathBuf,
    },
}
impl Options {
    fn limit(&self) -> Result<Option<Instant>> {
        ensure!(
            self.max_hours >= 0. && self.max_hours.is_finite(),
            "invalid hours"
        );
        if self.max_hours > 0. {
            return Ok(Some(
                Instant::now()
                    .checked_add(Duration::try_from_secs_f64(self.max_hours * 3600.)?)
                    .context("deadline out of range")?,
            ));
        }
        if let Some(time) = &self.deadline {
            let t = chrono::NaiveTime::parse_from_str(time, "%H:%M")?;
            let now = Local::now();
            let mut remaining = t - now.time();
            if remaining <= chrono::TimeDelta::zero() {
                remaining += chrono::TimeDelta::days(1);
            }
            return Ok(Some(Instant::now() + remaining.to_std()?));
        }
        Ok(None)
    }
}

struct Lock {
    _handle: File,
    path: PathBuf,
    token: String,
}
impl Lock {
    fn acquire(work: &Path) -> Result<Self> {
        fs::create_dir_all(work)?;
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(
                std::env::var_os("INDEX_LOCK_FILE")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| work.join(".launcher.lock")),
            )?;
        fs2::FileExt::try_lock_exclusive(&file)
            .context("another indexer holds the launcher lock")?;
        let path = work.join(".lock");
        let token = format!("{}-{}", std::process::id(), now());
        if path.try_exists()? {
            let old = read(&path)?;
            let pid = old["pid"]
                .as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .filter(|p| *p > 0)
                .context("unrecognized lock")?;
            #[cfg(unix)]
            {
                // Signal zero checks existence only. A permission error means busy.
                if unsafe { libc::kill(pid, 0) } == 0
                    || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
                {
                    anyhow::bail!("index lock held by {pid}")
                }
                fs::remove_file(&path)?;
            }
            #[cfg(not(unix))]
            anyhow::bail!("existing index lock for {pid}");
        }
        let mut tmp = tempfile::NamedTempFile::new_in(work)?;
        serde_json::to_writer(
            &mut tmp,
            &json!({"pid":std::process::id(),"token":token,"started":now()}),
        )?;
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(&path)?;
        Ok(Self {
            _handle: file,
            path,
            token,
        })
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        if read(&self.path).is_ok_and(|v| v["token"] == self.token) {
            let _ = fs::remove_file(&self.path);
        }
    }
}
fn main() -> Result<()> {
    let args = Options::parse();
    ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed))?;
    if let Some(Command::SyncStatus { pid, page }) = &args.command {
        ensure!(!args.no_upload, "sync-status requires upload");
        return pipeline::status::sync(&args, *pid, *page);
    }
    if let Some(Command::Health { inputs, output }) = &args.command {
        return health::build(inputs, output, std::io::stdin().lock());
    }
    if let (Some(input), Some(output)) = (&args.extract, &args.output) {
        let docs = extract::extract(input, output)?;
        println!("{docs} documents");
        return Ok(());
    }
    if args.status {
        println!(
            "{}",
            serde_json::to_string_pretty(&read(&args.work.join("public/rangefind/status.json"))?)?
        );
        return Ok(());
    }
    ensure!(
        !args.partial || args.no_upload,
        "partial builds require --no-upload and an isolated work directory"
    );
    ensure!(
        !args.roads_only || !args.no_road_indexes,
        "roads-only conflicts with no-road-indexes"
    );
    if args.check_store {
        let cfg = read(&args.config)?;
        let ids = cfg["regions"]
            .as_array()
            .context("missing regions")?
            .iter()
            .map(|r| r["id"].as_str().map(str::to_owned).context("missing id"))
            .collect::<Result<Vec<_>>>()?;
        let store = std::sync::Arc::new(store::Store::connect()?);
        for key in ["manifest.json", "manifest.min.json"] {
            let before = store.previous(key)?;
            store.verify_coverage(&before, &ids)?;
            let m: Value =
                serde_json::from_slice(before.bytes.as_deref().context("missing remote root")?)?;
            println!(
                "{} covers {} shards and {} documents",
                key,
                m["shards"].as_array().unwrap().len(),
                m["total"]
            );
        }
        if !args.regions.is_empty() {
            let db = read(&args.work.join("native-v1/state.json"))?;
            for k in &args.regions {
                ensure!(valid_id(k) && ids.contains(k), "unknown region");
                let row = &db["regions"][k];
                let identity = &row["builtFingerprint"];
                ensure!(
                    identity.is_string()
                        && (row["stagedFingerprint"] == *identity
                            || row["uploadedFingerprint"] == *identity),
                    "no staged index for {k}"
                );
                let prefix = format!("shards/{k}");
                let dir = args.work.join("public/rangefind").join(&prefix);
                ensure!(
                    pipeline::verify::inspect(&store, &dir, &prefix, identity, false)?,
                    "missing dependencies for {k}"
                );
            }
        }
        return Ok(());
    }
    let _lock = Lock::acquire(&args.work)?;
    if let Some(Command::RepairCoverage {
        base,
        regions,
        upload,
    }) = &args.command
    {
        ensure!(!(*upload && args.no_upload), "conflicting upload flags");
        return pipeline::refresh_coverage(&args.work, base, regions, *upload);
    }
    if let Some(Command::Lexicon { upload, regions }) = &args.command {
        return pipeline::lexicon(&args.work, *upload, regions);
    }
    if let Some(Command::Gc {
        apply,
        grace_days,
        state,
        report,
    }) = &args.command
    {
        let store = store::Store::connect()?;
        let report = gc::run(
            &store,
            &std::env::var("R2_BUCKET")?,
            *apply,
            *grace_days,
            state,
            report,
        )?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    pipeline::run(&args)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exclusive_and_token_checked() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let held = Lock::acquire(dir).unwrap();
        assert!(Lock::acquire(dir).is_err());
        save(&held.path, &json!({"token":"other"})).unwrap();
        drop(held);
        assert_eq!(read(&dir.join(".lock")).unwrap()["token"], "other");
    }
    #[test]
    fn safe_paths() {
        for s in ["", "../", "x/y", "..", "b\\a"] {
            assert!(!valid_id(s))
        }
        assert!(valid_id("british-columbia"));
    }
}

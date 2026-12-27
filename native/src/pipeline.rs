//! Durable stage transitions. Never advance a fingerprint before the output
//! is closed and installed, or an upload identity before its manifest lands.
mod bounds;
pub(crate) use bounds::refresh_coverage;
mod downloads;
mod early;
mod overlap;
mod parallel;
mod replication;
mod resume;
pub(crate) mod shared;
pub(crate) mod status;
pub(crate) mod verify;
use crate::{
    store::{Store, Tree},
    *,
};
use downloads::{Budget, Graph, Ready, Task};
use parallel::Workers;
use reqwest::{
    blocking::Client,
    header::{CONTENT_LENGTH, ETAG, LAST_MODIFIED},
};
use serde_json::json;
use std::{collections::HashSet, io::Read};

fn region_box(region: &Value) -> Result<Option<[f64; 4]>> {
    if region["bbox"].is_null() {
        return Ok(None);
    }
    let b: [f64; 4] = serde_json::from_value(region["bbox"].clone())?;
    ensure!(
        b[0] >= -90. && b[0] <= b[2] && b[2] <= 90. && b[1].abs() <= 180. && b[3].abs() <= 180.,
        "invalid coverage for {}",
        id(region)
    );
    Ok(Some(b))
}
fn neighbors(region: &Value, regions: &[Value]) -> Result<Value> {
    let Some(a) = region_box(region)? else {
        return Ok(json!([]));
    };
    let mut out = vec![];
    let width = |b: [f64; 4]| {
        if b[1] <= b[3] {
            b[3] - b[1]
        } else {
            360. + b[3] - b[1]
        }
    };
    let area = |b: [f64; 4]| width(b) * (b[2] - b[0]);
    let wrap = |x: f64| {
        if x > 180. {
            x - 360.
        } else if x < -180. {
            x + 360.
        } else {
            x
        }
    };
    for other in regions {
        if id(region) == id(other) || other["roadIndexes"] == false {
            continue;
        }
        let Some(b) = region_box(other)? else {
            continue;
        };
        let dy = a[2].min(b[2]) - a[0].max(b[0]);
        if dy < -0.02 {
            continue;
        }
        let dx = [-360., 0., 360.]
            .into_iter()
            .map(|d| (a[1] + width(a)).min(b[1] + d + width(b)) - a[1].max(b[1] + d))
            .fold(f64::NEG_INFINITY, f64::max);
        if dx < -0.04 || dx.max(0.) * dy.max(0.) >= 0.8 * area(a).min(area(b)).max(1e-9) {
            continue;
        }
        out.push(json!({"id":id(other),"bbox":[(b[0]-0.02).max(-90.),wrap(b[1]-0.02),(b[2]+0.02).min(90.),wrap(b[3]+0.02)]}));
    }
    out.sort_by(|a, b| id(a).cmp(id(b)));
    Ok(json!(out))
}
fn room(dir: &Path, reserve: u64, extra: u64) -> Result<()> {
    let have = fs2::available_space(dir)?;
    ensure!(
        have >= reserve.saturating_add(extra),
        "insufficient disk space in {} ({have} available, {reserve} reserved, {extra} needed)",
        dir.display()
    );
    Ok(())
}
fn remove(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    if path.is_dir() {
        fs::remove_dir_all(path)?
    } else {
        fs::remove_file(path)?
    }
    Ok(())
}
// A retry recovers a crash between either rename. Only generated directories
// in the indexer's own namespace are eligible for replacement.
fn recover(dest: &Path) -> Result<()> {
    let old = dest.with_extension("previous");
    if old.try_exists()? {
        if dest.try_exists()? {
            remove(&old)?
        } else {
            fs::rename(old, dest)?
        }
    }
    Ok(())
}
fn stage(dest: &Path, build: impl FnOnce(&Path) -> Result<Value>) -> Result<Value> {
    recover(dest)?;
    let tmp = dest.with_extension("partial");
    remove(&tmp)?;
    fs::create_dir_all(&tmp)?;
    let result = match build(&tmp) {
        Ok(v) => v,
        Err(e) => {
            remove(&tmp)?;
            return Err(e);
        }
    };
    let old = dest.with_extension("previous");
    if dest.try_exists()? {
        fs::rename(dest, &old)?
    }
    if let Err(e) = fs::rename(&tmp, dest) {
        recover(dest)?;
        return Err(e.into());
    }
    #[cfg(unix)]
    File::open(dest.parent().unwrap())?.sync_all()?;
    remove(&old)?;
    Ok(result)
}
fn attach_coverage(shard: &mut Value, manifest: &Value) {
    // A delta inherits the base geo schema, which alone cannot bound new rows.
    shard.as_object_mut().unwrap().remove("geo_coverage");
    let boxes = &manifest["geo"]["fields"]["location"]["coverage"];
    if manifest["generations"].is_null() && boxes.is_array() {
        shard["geo_coverage"] = boxes.clone();
    }
}
fn prune_shard(dir: &Path) -> Result<()> {
    for file in fs::read_dir(dir)? {
        let file = file?;
        let name = file.file_name();
        let name = name.to_str().context("invalid shard filename")?;
        if name == "_build" || (name.starts_with("manifest") && name.ends_with(".json")) {
            continue;
        }
        if name.starts_with("gen-") && file.file_type()?.is_dir() {
            prune_shard(&file.path())?;
        } else if name == "docs" && file.file_type()?.is_dir() {
            for part in fs::read_dir(file.path())? {
                let part = part?;
                if part.file_name() != "id-map.jsonl.gz" {
                    remove(&part.path())?;
                }
            }
        } else {
            remove(&file.path())?;
        }
    }
    Ok(())
}
fn retry<T>(mut request: impl FnMut() -> Result<T>, check: impl Fn() -> Result<()>) -> Result<T> {
    for attempt in 0..3 {
        check()?;
        match request() {
            Ok(v) => return Ok(v),
            Err(e)
                if attempt < 2
                    && e.chain().any(|c| {
                        c.is::<reqwest::Error>()
                            || c.downcast_ref::<std::io::Error>().is_some_and(|e| {
                                matches!(
                                    e.kind(),
                                    std::io::ErrorKind::TimedOut
                                        | std::io::ErrorKind::ConnectionReset
                                        | std::io::ErrorKind::UnexpectedEof
                                )
                            })
                    }) =>
            {
                eprintln!("Retrying source request after transient failure");
                std::thread::sleep(Duration::from_secs(2 << attempt));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}
// The catalog repeats the basename within its directory. Keep the old
// logical URL for cache identity so this URL migration does not invalidate
// completed corpora, downloaded files or road graphs.
fn geofabrik_url(source: &str) -> String {
    let leaf = source.rsplit('/').next().unwrap();
    format!("https://download.geofabrik.de/{source}/{leaf}-latest.osm.pbf")
}

struct Input {
    path: PathBuf,
    key: String,
    modified: String,
    url: Option<String>,
    size: u64,
}
impl Input {
    fn describe(region: &Value, dir: &Path, client: &Client) -> Result<Self> {
        if let Some(file) = region["pbf"].as_str() {
            let path = fs::canonicalize(file)?;
            let m = path.metadata()?;
            ensure!(m.is_file() && m.len() > 0, "invalid pinned PBF");
            let key = digest(&json!([
                path,
                m.len(),
                m.modified()?
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_nanos() as u64
            ]));
            return Ok(Self {
                key,
                modified: chrono::DateTime::<Utc>::from(m.modified()?).to_rfc2822(),
                url: None,
                path,
                size: m.len(),
            });
        }
        let source = region["geofabrik"]
            .as_str()
            .context("missing geofabrik source")?;
        ensure!(
            source.split('/').all(valid_id),
            "invalid source path {source}"
        );
        let logical = format!("https://download.geofabrik.de/{source}-latest.osm.pbf");
        let url = geofabrik_url(source);
        let response = client
            .head(&url)
            .timeout(Duration::from_secs(45))
            .send()?
            .error_for_status()?;
        let read = |name| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned()
        };
        let modified = read(LAST_MODIFIED);
        let size = read(CONTENT_LENGTH).parse::<u64>()?;
        ensure!(
            size > 0 && (!modified.is_empty() || !read(ETAG).is_empty()),
            "unversioned extract {url}"
        );
        Ok(Self {
            key: digest(&json!([logical, modified, size, read(ETAG)])),
            modified,
            // Use the exact extract that supplied the identity, even if
            // the latest alias rolls over between HEAD and GET.
            url: Some(response.url().to_string()),
            path: dir.join("source.osm.pbf"),
            size,
        })
    }
    fn acquire(
        &self,
        client: &Client,
        budget: &Budget,
        reserve: u64,
        check: &impl Fn() -> Result<()>,
    ) -> Result<()> {
        let Some(url) = &self.url else { return Ok(()) };
        let marker = self.path.with_extension("identity");
        if self.path.metadata().is_ok_and(|m| m.len() == self.size)
            && load(&marker, Value::Null)? == self.key
        {
            return Ok(());
        }
        let base = self.path.parent().unwrap();
        budget.with_room(base, reserve, self.size, || {
            let k = base.file_name().unwrap().to_string_lossy();
            eprintln!("[{}] downloading {k} ({} bytes)", now(), self.size);
            match self.resume(client, url, check) {
                Ok(true) => return save(&marker, &json!(self.key)),
                Ok(false) => (),
                Err(e) => {
                    check()?;
                    eprintln!("Restarting {k} download after failed resume: {e}");
                }
            }
            let started = Instant::now();
            let mut part = tempfile::NamedTempFile::new_in(base)?;
            let mut r = client.get(url).send()?.error_for_status()?;
            ensure!(
                r.content_length().is_none_or(|n| n == self.size),
                "changed PBF size"
            );
            if !self.modified.is_empty() {
                ensure!(
                    r.headers().get(LAST_MODIFIED).and_then(|x| x.to_str().ok())
                        == Some(&self.modified),
                    "PBF changed between HEAD and download"
                );
            }
            let mut buf = vec![0u8; 512 * 1024];
            let mut received = 0u64;
            loop {
                if let Err(e) = check() {
                    if received > 0 && received < self.size {
                        part.persist(self.resume_path())?;
                    }
                    return Err(e);
                }
                let n = r.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                received += n as u64;
                ensure!(received <= self.size, "oversized PBF");
                part.write_all(&buf[..n])?
            }
            ensure!(
                part.as_file().metadata()?.len() == self.size,
                "short PBF download"
            );
            part.as_file().sync_all()?;
            part.persist(&self.path)?;
            save(&marker, &json!(self.key))?;
            eprintln!(
                "[{}] downloaded {k} ({} bytes in {:.1}s)",
                now(),
                self.size,
                started.elapsed().as_secs_f64()
            );
            Ok(())
        })
    }
}
struct Job<'a> {
    args: &'a Options,
    config: Value,
    regions: Vec<Value>,
    profiles: Vec<String>,
    root: PathBuf,
    work: PathBuf,
    db: Value,
    store: Option<std::sync::Arc<Store>>,
    reserve: u64,
    deadline: Option<Instant>,
    last_status: Option<Instant>,
}
impl Job<'_> {
    fn selected(&self, r: &Value) -> bool {
        self.args.regions.is_empty() || self.args.regions.iter().any(|s| s == id(r))
    }
    fn expired(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d) || STOP.load(Ordering::Relaxed)
    }
    fn check(&self) -> Result<()> {
        running()?;
        ensure!(!self.expired(), "deadline reached, checkpoint retained");
        Ok(())
    }
    fn data(&self, k: &str) -> PathBuf {
        self.args.work.join("regions").join(k).join("data")
    }
    fn base(&self, k: &str) -> PathBuf {
        self.data(k).join("osm-enriched-places.jsonl.gz")
    }
    fn pending(&self, k: &str) -> PathBuf {
        self.data(k).join("osm-enriched-places.jsonl.pending.gz")
    }
    fn corpus(&self, k: &str) -> PathBuf {
        if self.db["regions"][k]["pending"] == true {
            self.pending(k)
        } else {
            self.base(k)
        }
    }
    // Keep both names readable until state.json durably names the new base.
    // On replay, rename of two links to the same inode can be a no-op.
    fn promote(&mut self, k: &str) -> Result<()> {
        if self.db["regions"][k]["pending"] != true {
            return Ok(());
        }
        let pending = self.pending(k);
        let data = self.data(k);
        let link = data.join(".promoting-enriched.gz");
        let file = File::open(&pending)?;
        ensure!(
            self.db["regions"][k]["bytes"] == file.metadata()?.len(),
            "incomplete pending input for {k}"
        );
        file.sync_all()?;
        if link.try_exists()? {
            fs::remove_file(&link)?;
        }
        fs::hard_link(&pending, &link)?;
        remove(&data.join("osm-enriched-places.jsonl.meta.json"))?;
        fs::rename(&link, self.base(k))?;
        if link.try_exists()? {
            fs::remove_file(&link)?;
        }
        #[cfg(unix)]
        File::open(&data)?.sync_all()?;
        self.db["regions"][k]["pending"] = json!(false);
        self.checkpoint()?;
        fs::remove_file(pending)?;
        Ok(())
    }
    // A crash after the checkpoint may leave a second name for the base.
    // Never remove a distinct file, even if it has the expected length.
    #[cfg(unix)]
    fn recover_promotion(&self, k: &str) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let pending = self.pending(k);
        if self.db["regions"][k]["pending"] == false
            && pending.try_exists()?
            && self.base(k).try_exists()?
        {
            let a = pending.metadata()?;
            let b = self.base(k).metadata()?;
            if (a.dev(), a.ino()) == (b.dev(), b.ino()) {
                fs::remove_file(pending)?;
            }
        }
        Ok(())
    }
    fn checkpoint(&self) -> Result<()> {
        save(&self.work.join("state.json"), &self.db)
    }
    fn progress(&mut self, phase: &str, current: &str) -> Result<()> {
        eprintln!("[{}] {phase} {current}", now());
        self.db["run"]["phase"] = json!(phase);
        self.db["run"]["currentRegion"] = json!(current);
        self.db["run"]["updatedAt"] = json!(now());
        self.checkpoint()?;
        self.write_status()
    }

    fn write_status(&mut self) -> Result<()> {
        let status = status::render(&self.db, &self.regions, &self.profiles, self.endpoints());
        save(&self.root.join("status.json"), &status)?;
        if let Some(store) = &self.store {
            if self
                .last_status
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(120))
                || self.db["run"]["status"] != "running"
            {
                self.last_status = Some(Instant::now());
                if let Err(e) = store.send("status.json", serde_json::to_vec(&status)?) {
                    eprintln!("status update failed: {e}")
                }
            }
        }
        Ok(())
    }
    fn endpoints(&self) -> Value {
        let mut e = json!({"discovery":".well-known/rangefind.json","status":"status.json","manifest":"manifest.min.json"});
        if !self.profiles.is_empty() {
            e["routeCatalog"] = json!("routes/catalog.json");
        }
        e
    }
}
fn address_records(prepared: &Value, k: &str) -> u64 {
    prepared["regions"][k]["sources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["identity"]["records"].as_u64())
        .fold(0, u64::saturating_add)
}
impl Workers<'_, '_> {
    fn check(&self) -> Result<()> {
        running()?;
        ensure!(!self.expired(), "deadline reached, checkpoint retained");
        Ok(())
    }
    fn expired(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d) || STOP.load(Ordering::Relaxed)
    }
    fn region(&self, region: &Value, prepared: &Value, input: Ready) -> Result<()> {
        let budget = &self.budget;
        let Ready {
            source,
            key,
            extract,
            graphs,
            mut config,
        } = input;
        let k = id(region);
        let dir = self.args.work.join("regions").join(k);
        let data = dir.join("data");
        fs::create_dir_all(&data)?;
        if extract {
            let raw = data.join("places.partial.gz");
            let marker = data.join("places.partial.json");
            let meta = load(&marker, Value::Null)?;
            let count = if meta["source"] == source.key
                && raw
                    .metadata()
                    .is_ok_and(|m| Some(m.len()) == meta["bytes"].as_u64())
            {
                meta["docs"].as_u64().context("corrupt place checkpoint")?
            } else {
                self.progress("extracting", k)?;
                remove(&marker)?;
                remove(&raw)?;
                let docs = budget.with_room(&dir, self.reserve, source.size / 2, || {
                    extract::extract(&source.path, &raw)
                })?;
                save(
                    &marker,
                    &json!({"source":source.key,"docs":docs,"bytes":raw.metadata()?.len()}),
                )?;
                docs
            };
            self.check()?;
            self.progress("enriching", k)?;
            let corpus = self.lock().pending(k);
            let records = address_records(prepared, k);
            let cache = std::env::var("ADDRESS_CANDIDATE_CACHE").as_deref() != Ok("0");
            let extra = raw
                .metadata()?
                .len()
                .saturating_add(count.saturating_mul(128))
                .saturating_add(records.saturating_mul(if cache { 256 } else { 180 }));
            let has_sources = prepared["regions"][k]["sources"]
                .as_array()
                .is_some_and(|x| !x.is_empty());
            // A legacy pending file is disposable only after its replacement is
            // complete. Do not let a stale state record authorize different bytes.
            {
                let mut job = self.lock();
                if job.db["regions"][k]["pending"] == true {
                    job.db["regions"][k]["corpusKey"] = Value::Null;
                    job.checkpoint()?;
                }
            }
            let summary = if has_sources {
                budget.with_room(&dir, self.reserve, extra, || {
                    rf_addresses::enrich_with_control(&raw, &corpus, region, prepared, &|| {
                        self.expired()
                    })
                })?
            } else {
                fs::rename(&raw, &corpus)?;
                json!({"docs":count,"additionalSources":[]})
            };
            {
                let mut job = self.lock();
                let row = &mut job.db["regions"][k];
                if row["builtFingerprint"].is_string() && row["builtCorpusKey"].is_null() {
                    row["builtCorpusKey"] = row["corpusKey"].clone();
                }
                row["pending"] = json!(true);
                row["corpusKey"] = json!(key);
                row["docs"] = summary["docs"].clone();
                row["additionalSources"] = summary["additionalSources"].clone();
                row["bytes"] = json!(corpus.metadata()?.len());
                row["pbfLastModified"] = json!(source.modified);
                row["pbfIdentity"] = json!(source.key);
                row["enrichment"] = summary;
                job.checkpoint()?;
            }
            remove(&raw)?;
            remove(&marker)?;
            if !cache && has_sources {
                remove(&data.join("address-candidates.jsonl.gz.meta.json"))?;
                remove(&data.join("address-candidates.jsonl.gz"))?;
            }
        }
        // Apply the new default only to pending builds. Existing fingerprints
        // and uploaded checkpoints remain valid for both reader formats.
        if graphs.iter().any(|g| g.build) && config["compact"].is_null() {
            config["compact"] = json!(true);
        }
        let mut roads = rf_roads::Source::new(
            &source.path,
            &dir,
            graphs.iter().filter(|g| g.build).count(),
        )?
        .with_partition_cache();
        for Graph {
            profile,
            identity,
            published,
            build,
        } in graphs
        {
            self.check()?;
            let path = format!("routes/{profile}/{k}");
            let dest = self.root.join(&path);
            if build {
                self.progress("roads", &format!("{k}/{profile}"))?;
                let manifest = match budget.with_room(
                    &dir,
                    self.reserve,
                    source
                        .size
                        .saturating_add(rf_roads::PARTITION_BYTES_PER_PROFILE),
                    || stage(&dest, |tmp| roads.build(tmp, &profile, &config)),
                ) {
                    Err(e) if e.is::<rf_roads::NoNetwork>() => {
                        let mut job = self.lock();
                        job.db["regions"][k]["roadIndexes"][&profile] = json!({"builtFingerprint":identity,"unavailable":true,"reason":e.to_string()});
                        job.checkpoint()?;
                        continue;
                    }
                    other => other?,
                };
                let mut job = self.lock();
                let cells = roads.partition_stats();
                job.db["regions"][k]["roadIndexes"][&profile] = json!({"builtFingerprint":identity,"partitions":{"reused":cells.reused,"rebuilt":cells.rebuilt,"gzipReused":cells.gzip_reused,"cacheBytes":cells.bytes},"manifest":manifest,"neighbors":config["portalRegions"],"dataVersion":source.modified});
                job.checkpoint()?;
            }
            if let Some(store) = &self.store {
                if !published {
                    store.tree(&dest, &path)?;
                    let mut job = self.lock();
                    job.db["regions"][k]["roadIndexes"][&profile]["uploadedFingerprint"] =
                        json!(identity);
                    job.checkpoint()?;
                }
                if !self.args.keep_artifacts {
                    remove(&dest)?;
                }
            }
        }
        if source.url.is_some() && !self.args.keep_artifacts {
            remove(&source.resume_path())?;
            remove(&source.path)?;
            remove(&source.path.with_extension("identity"))?
        }
        Ok(())
    }
}
impl Job<'_> {
    fn catalog(&mut self) -> Result<()> {
        if self.profiles.is_empty() {
            return Ok(());
        }
        let mut indexes = vec![];
        for r in &self.regions {
            if r["roadIndexes"] == false {
                continue;
            }
            let k = id(r);
            for profile in &self.profiles {
                let row = &self.db["regions"][k]["roadIndexes"][profile];
                if row["unavailable"] == true {
                    continue;
                }
                ensure!(
                    row["builtFingerprint"].is_string()
                        && row["manifest"]["format"] == "rfroutegraph-v1",
                    "missing {k}/{profile} graph"
                );
                ensure!(
                    self.store.is_none() || row["uploadedFingerprint"] == row["builtFingerprint"],
                    "unpublished {k}/{profile} graph"
                );
                let mut src = json!({"dataVersion":row["dataVersion"]});
                if let Some(g) = r["geofabrik"].as_str() {
                    src["url"] = json!(geofabrik_url(g));
                }
                // Keep a single portal directory in the embedded manifest.
                // Both the federated reader and remote GC use this descriptor.
                let mut v = json!({
                    "region": k,
                    "profile": profile,
                    "base": format!("routes/{profile}/{k}/"),
                    "bbox": r["bbox"],
                    "manifest": row["manifest"],
                    "source": src,
                    "neighbors": row["neighbors"].as_array().into_iter().flatten().map(id).collect::<Vec<_>>()
                });
                for f in ["groups", "countryCodes", "subdivisionCodes"] {
                    if r[f].is_array() {
                        v[f] = r[f].clone();
                    }
                }
                indexes.push(v);
            }
        }
        let catalog = json!({"format":"rangefind-route-catalog-v1","routeGraphFormat":"rfroutegraph-v1","portalFormat":"rfrouteportals-v2","coverage":"federated-regions","requiresAllStopsInOneRegion":false,"profiles":self.profiles,"indexes":indexes});
        let key = "routes/catalog.json";
        if let Some(store) = &self.store {
            let prior = store.previous(key)?;
            if let Some(data) = &prior.bytes {
                let old: Value = serde_json::from_slice(data)?;
                let new: HashSet<_> = indexes
                    .iter()
                    .map(|v| (v["region"].as_str(), v["profile"].as_str()))
                    .collect();
                for item in old["indexes"].as_array().context("bad road catalog")? {
                    ensure!(
                        new.contains(&(item["region"].as_str(), item["profile"].as_str())),
                        "refusing to drop a published road graph"
                    );
                }
            }
            store.commit(key, serde_json::to_vec(&catalog)?, prior)?;
            self.db["roadCatalogPublishedCount"] = json!(indexes.len());
            self.db["roadCatalogPublishedAt"] = json!(now());
            self.checkpoint()?;
        }
        save(&self.root.join(key), &catalog)
    }
    fn frozen(&self, ids: &[String], total: u64) -> Result<Option<(PathBuf, Value)>> {
        let base = self.work.join("stats");
        let file = base.join("scoring-stats.json");
        recover(&base)?;
        // Both builders use rfdf-v1. Reuse the exact frozen baseline only
        // for the same region set, analysis profile and acceptable drift.
        let legacy = self.args.work.join("scoring-stats");
        let candidate = if !file.exists() && !self.args.partial {
            &legacy
        } else {
            &base
        };
        let old = load(&candidate.join("scoring-stats.json"), Value::Null)?;
        let old_total = old["total"].as_u64().unwrap_or_default();
        let changed = old["inputs"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| v["id"].as_str())
            .ne(ids.iter().map(|k| Some(k.as_str())));
        let drift = old_total.abs_diff(total) as f64 / (old_total.max(1) as f64);
        if changed
            || old_total == 0
            || old["format"] != "rfscoringstats-v1"
            || old["analysis"]
                != json!({"profile":"multi-v1","languages":["en","fr"],"primary":"en","languageField":"","detect":true,"stemming":"light","stopwords":"default","foldDiacritics":true,"minLength":2})
            || (self.args.force_stats && self.db["session"]["forcedStats"] != true)
            || drift > self.config["statsDriftRatio"].as_f64().unwrap_or(0.1)
            || !old["df_file"].as_str().is_some_and(|f| {
                Path::new(f).file_name().and_then(|v| v.to_str()) == Some(f)
                    && candidate
                        .join(f)
                        .metadata()
                        .is_ok_and(|m| m.is_file() && m.len() > 4)
            })
        {
            return Ok(None);
        }
        Ok(Some((candidate.join("scoring-stats.json"), old)))
    }
    fn score(&mut self, inputs: &[(String, PathBuf)]) -> Result<(PathBuf, Value)> {
        let ids: Vec<_> = inputs.iter().map(|(k, _)| k.clone()).collect();
        let total = ids
            .iter()
            .filter_map(|k| self.db["regions"][k]["docs"].as_u64())
            .sum();
        if let Some(stats) = self.frozen(&ids, total)? {
            return Ok(stats);
        }
        let base = self.work.join("stats");
        let file = base.join("scoring-stats.json");
        ensure!(
            self.args.regions.is_empty() || self.args.partial,
            "global stats regeneration requires a complete run"
        );
        self.progress("scoring", "")?;
        let summary = stage(&base, |tmp| {
            rf_search::stats(inputs, tmp)?;
            read(&tmp.join("scoring-stats.json"))
        })?;
        ensure!(
            summary["total"] == total,
            "stats do not match extracted total"
        );
        self.db["session"]["forcedStats"] = json!(true);
        self.checkpoint()?;
        Ok((file, summary))
    }
}
impl Workers<'_, '_> {
    fn search_checkpoint(
        &self,
        region: &Value,
        stats_key: &str,
        dest: &Path,
        entry: &Value,
    ) -> Result<(String, bool, bool)> {
        let identity = digest(&json!([
            "rf-native-search-v1",
            entry["corpusKey"],
            region,
            stats_key
        ]));
        let published = self.store.is_some() && entry["uploadedFingerprint"] == identity;
        let complete = dest.join("manifest.min.json").is_file()
            && dest.join("manifest.json").is_file()
            && dest.join("_build/identity.json").is_file()
            && read(&dest.join("_build/identity.json"))? == identity
            && (published
                || entry["cleaned"] != true
                || (self.store.is_some() && entry["stagedFingerprint"] == identity))
            && [
                "terms.jsonl.gz",
                rf_search::sidecar::name(&dest.join("_build")),
                "types.json",
            ]
            .iter()
            .all(|name| dest.join("_build").join(name).is_file());
        let reused = complete && entry["builtFingerprint"] == identity;
        Ok((identity, published, reused))
    }
    fn build(&self, region: &Value, stats: &Path, stats_key: &str) -> Result<PathBuf> {
        self.search(region, stats, stats_key, false)
    }
    fn search(
        &self,
        region: &Value,
        stats: &Path,
        stats_key: &str,
        early: bool,
    ) -> Result<PathBuf> {
        let (dest, identity) = self.prepare_search(region, stats, stats_key)?;
        self.upload_search(id(region), dest, identity, early)
    }
    fn prepare_search(
        &self,
        region: &Value,
        stats: &Path,
        stats_key: &str,
    ) -> Result<(PathBuf, String)> {
        let k = id(region);
        let prefix = format!("shards/{k}");
        let dest = self.root.join(&prefix);
        recover(&dest)?;
        let entry = self.lock().db["regions"][k].clone();
        let (identity, published, reused) =
            self.search_checkpoint(region, stats_key, &dest, &entry)?;
        // A checkpoint proves what was uploaded at the time, not what still
        // exists. Check remote bases before carrying any packs into a delta.
        let mut missing = false;
        if let Some(store) = &self.store {
            let remote_base = entry["cleaned"] == true
                && entry["builtFingerprint"].is_string()
                && entry["uploadedFingerprint"] == entry["builtFingerprint"];
            if (reused && (published || entry["stagedFingerprint"] == identity))
                || (remote_base && dest.join("manifest.json").is_file())
            {
                missing = !verify::shard(store, &dest, &prefix, &entry["builtFingerprint"])?;
                if missing {
                    eprintln!(
                        "[{}] restoring missing {k} dependencies from saved corpus",
                        now()
                    );
                }
            }
            if reused
                && !missing
                && !published
                && !self.args.finalize_only
                && region["overrides"]["geoCapsules"] != true
                && read(&dest.join("manifest.min.json"))?["docs"]["pointers"].is_object()
            {
                let corpus = self.lock().corpus(k);
                let extra = entry["docs"].as_u64().unwrap_or(0).saturating_mul(400);
                self.progress("grouping", k)?;
                self.budget
                    .with_room(&self.args.work, self.reserve, extra, || {
                        stage(&dest, |tmp| {
                            let m = rf_search::regroup(&dest, &corpus, tmp)?;
                            if entry["stagedFingerprint"] == identity {
                                // Retain the original checkpoint until the new page packs
                                // and all inherited remote dependencies pass readback.
                                store.upload_tree(tmp, &prefix, Tree::SearchPacks)?;
                                ensure!(
                                    verify::shard(store, tmp, &prefix, &entry["builtFingerprint"])?,
                                    "incomplete converted shard"
                                );
                            }
                            Ok(m)
                        })
                    })?;
            }
        }
        // The UK may have been built first. Rebase a verified, staged UK
        // shard only once GB is durable. A failed conversion never swaps
        // the active directory or invalidates the old checkpoint.
        let rebase = k == "united-kingdom"
            && reused
            && !missing
            && !published
            && !self.args.finalize_only
            && entry["stagedFingerprint"] == identity
            && read(&dest.join("manifest.min.json"))?["generations"].is_null();
        let shared = if !reused || missing || rebase {
            self.shared_base(region, stats_key)?
        } else {
            None
        };
        if !reused || missing || shared.is_some() {
            ensure!(
                !self.args.finalize_only,
                "stale shard during finalization: {k}"
            );
            let mut config = region.clone();
            config["docPageSize"] = json!(8);
            config["adaptiveDocPages"] = json!(true);
            config["mixedDocPages"] = json!(true);
            config["numericDocDeltas"] = json!(true);
            // Apply format preferences only after validating the checkpoint.
            // Rangefind 2.0 readers combine legacy bases, compact 1.3 deltas,
            // and v2 generations. Do not change the corpus fingerprint or force
            // completed shards through another build just to migrate storage.
            if self.lock().config["compactSearchV4"] == true {
                rf_search::enable_rangefind_v2_search(&mut config);
            } else if self.lock().config["compactSearchV3"] == true {
                rf_search::enable_compact_search(&mut config);
            }
            config["privateIdMap"] = json!(self.store.is_some());
            config["docs"] = entry["docs"].clone();
            config["osmDocs"] = entry["enrichment"]["osmDocs"].clone();
            if config["osmDocs"].is_null()
                && entry["additionalSources"]
                    .as_array()
                    .is_some_and(Vec::is_empty)
            {
                config["osmDocs"] = entry["docs"].clone();
            }
            config["additionalSources"] = entry["additionalSources"].clone();
            config["scoringStats"] = json!(stats);
            config["meta"] = json!({"generator":"osm-rangefind-index-rust","generated_by":self.lock().config["publisher"],"region":k,"data_version":entry["pbfLastModified"]});
            if let Some(g) = region["geofabrik"].as_str() {
                config["meta"]["source_url"] = json!(geofabrik_url(g));
            }
            for opt in ["maxGenerations", "maxDeletedRatio", "maxDeltaRatio"] {
                config[opt] = self.lock().config[opt].clone();
            }
            let remote = if let Some(store) = &self.store {
                entry["builtFingerprint"].is_string()
                    && entry["uploadedFingerprint"] == entry["builtFingerprint"]
                    && entry["cleaned"] == true
                    && dest.join("manifest.min.json").is_file()
                    && store
                        .previous(&format!("{prefix}/manifest.min.json"))?
                        .bytes
                        .as_deref()
                        == Some(fs::read(dest.join("manifest.min.json"))?.as_slice())
            } else {
                false
            };
            config["remoteBase"] = json!(remote);
            let schema = digest(&json!(["rf-native-search-v1", region, stats_key]));
            let update = !missing
                && entry["schema"] == schema
                && entry["pending"] == true
                && entry["builtFingerprint"].is_string()
                && (entry["cleaned"] != true || remote)
                && load(&dest.join("_build/identity.json"), Value::Null)?
                    == entry["builtFingerprint"];
            let base = self.lock().base(k);
            let docs = entry["docs"].clone();
            let extra = entry["bytes"]
                .as_u64()
                .unwrap_or(0)
                .saturating_mul(2)
                .max(docs.as_u64().unwrap_or(0).saturating_mul(800));
            self.progress("building", k)?;
            let corpus = self.lock().corpus(k);
            if rebase && !self.budget.available(&self.args.work, self.reserve, extra) {
                return Ok((dest, identity));
            }
            let converted = self
                .budget
                .with_room(&self.args.work, self.reserve, extra, || {
                    let attempt = stage(&dest, |tmp| {
                        let m = if let Some((owner, old)) = &shared {
                            shared::build(owner, old, &corpus, tmp, &config)?
                        } else if update {
                            rf_search::update(&dest, &base, &corpus, tmp, &config)?
                        } else {
                            rf_search::build(&corpus, tmp, &config)?
                        };
                        ensure!(m["total"] == docs, "{k} shard lost documents");
                        save(&tmp.join("_build/identity.json"), &json!(identity))?;
                        if rebase {
                            let store = self.store.as_ref().context("missing store")?;
                            store.upload_tree(tmp, &prefix, Tree::SearchPacks)?;
                            ensure!(
                                verify::shard(store, tmp, &prefix, &entry["builtFingerprint"])?,
                                "incomplete shared UK shard"
                            );
                            prune_shard(tmp)?;
                        }
                        Ok(m)
                    });
                    match attempt {
                        Err(e) if e.is::<shared::NoDelta>() && !rebase => stage(&dest, |tmp| {
                            let m = rf_search::build(&corpus, tmp, &config)?;
                            ensure!(m["total"] == docs, "{k} shard lost documents");
                            save(&tmp.join("_build/identity.json"), &json!(identity))?;
                            Ok(m)
                        }),
                        other => other,
                    }
                });
            if rebase {
                if let Err(e) = converted {
                    recover(&dest)?;
                    self.check()?;
                    ensure!(
                        read(&dest.join("_build/identity.json"))? == identity,
                        "missing previous UK checkpoint"
                    );
                    eprintln!("[{}] keeping verified UK checkpoint: {e:#}", now());
                }
                return Ok((dest, identity));
            }
            converted?;
            let mut job = self.lock();
            let entry = &mut job.db["regions"][k];
            entry["builtCorpusKey"] = entry["corpusKey"].clone();
            entry["builtFingerprint"] = json!(identity);
            entry["schema"] = json!(schema);
            entry["cleaned"] = json!(
                remote
                    && update
                    && !dest.join("docs/packs").is_dir()
                    && !dest.join("docs/page-packs").is_dir()
            );
            entry["uploadedFingerprint"] = Value::Null;
            entry["stagedFingerprint"] = Value::Null;
            job.checkpoint()?;
        }
        Ok((dest, identity))
    }
    fn upload_search(
        &self,
        k: &str,
        dest: PathBuf,
        identity: String,
        early: bool,
    ) -> Result<PathBuf> {
        self.check()?;
        let prefix = format!("shards/{k}");
        if let Some(store) = &self.store {
            let row = self.lock().db["regions"][k].clone();
            ensure!(
                row["builtFingerprint"] == identity
                    && read(&dest.join("_build/identity.json"))? == identity,
                "changed build awaiting upload for {k}"
            );
            let staged = row["stagedFingerprint"] == identity;
            if row["uploadedFingerprint"] == identity {
                // The immutable graph was checked above. Repair missing
                // canonical metadata from retained files without a rebuild.
                for name in ["manifest.json", "manifest.min.json"] {
                    let key = format!("{prefix}/{name}");
                    let prior = store.previous(&key)?;
                    if prior.bytes.is_none() {
                        store.commit(&key, fs::read(dest.join(name))?, prior)?;
                    }
                }
            } else if !(early && staged) {
                self.progress(if early { "staging" } else { "uploading" }, k)?;
                if !staged {
                    store.upload_tree(&dest, &prefix, Tree::SearchPacks)?;
                    ensure!(
                        verify::shard(store, &dest, &prefix, &row["builtFingerprint"])?,
                        "missing remote dependencies for {k}"
                    );
                }
                if !early {
                    store.upload_tree(&dest, &prefix, Tree::SearchMetadata)?;
                }
                let mut job = self.lock();
                let row = &mut job.db["regions"][k];
                if early {
                    row["stagedFingerprint"] = json!(identity);
                    eprintln!("[{}] staged search packs {k}", now());
                } else {
                    row["uploadedFingerprint"] = json!(identity);
                    row["stagedFingerprint"] = Value::Null;
                }
                job.checkpoint()?;
            }
            if !self.args.keep_artifacts || self.args.prune {
                let mut job = self.lock();
                let row = &job.db["regions"][k];
                ensure!(
                    row["builtFingerprint"] == identity
                        && (row["uploadedFingerprint"] == identity
                            || (early && row["stagedFingerprint"] == identity)),
                    "cleanup identity mismatch"
                );
                // Persist the pruning flag first so a killed cleanup cannot be mistaken
                // for a complete local build on the next --no-upload invocation.
                job.db["regions"][k]["cleaned"] = json!(true);
                job.checkpoint()?;
                drop(job);
                prune_shard(&dest)?;
            }
        }
        if !early {
            self.lock().promote(k)?;
        }
        Ok(dest)
    }
}
// A sharded root only needs field names. Facet counts and codes remain
// local to each generation, including a pinned sibling's retained metadata.
fn intersect_facets(
    common: &mut Option<serde_json::Map<String, Value>>,
    path: &Path,
    m: &Value,
) -> Result<()> {
    let mut retain = |leaf: &Value| {
        let fields = &leaf["facets"];
        if let Some(names) = common {
            names.retain(|key, _| fields.get(key).is_some());
        } else {
            let mut names = serde_json::Map::new();
            if let Some(fields) = fields.as_object() {
                for key in fields.keys() {
                    names.insert(key.clone(), json!({}));
                }
            }
            *common = Some(names);
        }
    };
    if let Some(rows) = m["generations"].as_array() {
        for (n, row) in rows.iter().enumerate() {
            // A pinned sibling has a retained local base. Deltas may use
            // immutable content hashes instead of generation numbers.
            let name = if n == 0 {
                "manifest.gen0000.min.json"
            } else {
                let file = row["manifest"].as_str().context("missing delta manifest")?;
                let key = file
                    .strip_prefix("gen-")
                    .and_then(|s| s.strip_suffix("/manifest.min.json"))
                    .context("invalid delta manifest")?;
                ensure!(
                    !key.is_empty()
                        && key.bytes().all(|b| b.is_ascii_hexdigit())
                        && row["path"] == format!("gen-{key}/"),
                    "inconsistent delta manifest"
                );
                file
            };
            retain(&read(&path.join(name))?);
        }
    } else {
        retain(m);
    }
    Ok(())
}

impl Job<'_> {
    fn root_manifest(&mut self, paths: &[PathBuf], stats: &Value, ids: &[String]) -> Result<Value> {
        let mut shards = vec![];
        let mut total = 0u64;
        let mut first = Value::Null;
        let mut shared_key = None;
        let mut compact_shard = false;
        let mut v2_shard = false;
        let mut facets = None;
        for (r, path) in self.regions.iter().zip(paths) {
            let k = id(r);
            let m = read(&path.join("manifest.min.json"))?;
            v2_shard |= rf_search::requires_v2_reader(&m);
            compact_shard |= rf_search::requires_compact_reader(&m);
            intersect_facets(&mut facets, path, &m)?;
            if k == "united-kingdom"
                && shared::pinned(shared::CHILD, &m["generations"][0])?.is_some()
            {
                shared_key = Some(digest(&m["generations"]));
            }
            if first.is_null() {
                first = m.clone()
            }
            ensure!(
                m["analysis"] == first["analysis"],
                "incompatible shard analysis"
            );
            let n = m["total"].as_u64().context("invalid shard total")?;
            total += n;
            let bbox = if r["bbox"].is_null() {
                stats["inputs"]
                    .as_array()
                    .and_then(|a| a.iter().find(|s| id(s) == k))
                    .map(|s| s["bbox"].clone())
                    .unwrap_or(Value::Null)
            } else {
                r["bbox"].clone()
            };
            let mut s = json!({"id":k,"path":format!("shards/{k}/"),"manifest":"manifest.min.json","total":n,"bbox":bbox,"features":{}});
            attach_coverage(&mut s, &m);
            bounds::reuse(path, &mut s, &m)?;
            if r["groups"].is_array() {
                s["groups"] = r["groups"].clone();
            }
            for key in ["facetSummaryUint32", "geoCapsules", "geoCategoryCells"] {
                if m["features"][key] == true {
                    s["features"][key] = json!(true);
                }
            }
            shards.push(s);
        }
        let mut features = json!({"shards":true});
        for key in ["facetSummaryUint32", "geoCapsules", "geoCategoryCells"] {
            features[key] = json!(shards.iter().all(|s| s["features"][key] == true));
        }
        let mut meta = first["meta"].clone();
        for key in ["region", "data_version", "source_url", "additional_sources"] {
            meta.as_object_mut().unwrap().remove(key);
        }
        let mut root = json!({"format":"rangefind-sharded-v1","built_at":now(),"total":total,"shards":shards,"numbers":first["numbers"],"booleans":first["booleans"],"geo":first["geo"],"scoring_stats":{"total":stats["total"],"df_terms":stats["df_terms"]},"features":features,"facets":facets,"meta":meta,"endpoints":self.endpoints()});
        let key = digest(&json!([
            ids.iter()
                .map(|k| &self.db["regions"][k]["builtFingerprint"])
                .collect::<Vec<_>>(),
            self.args.no_text_routing,
            self.args.no_suggest_routing,
            self.args.no_category_lexicon
        ]));
        let compact_prefixes = self.config["autocompleteFstV2"] == true;
        let key = if compact_prefixes && !self.args.no_suggest_routing {
            digest(&json!([key, "rf-prefix-fst-v2"]))
        } else {
            key
        };
        // An optional late rebase keeps the same corpus identity but
        // changes the ordinal hints in its routing sidecars.
        let key = shared_key.map_or_else(|| key.clone(), |d| digest(&json!([key, d])));
        let cache = self.work.join("routing.json");
        let cached = load(&cache, Value::Null)?;
        let mut blocks = json!({});
        if cached["identity"] == key
            && cached["files"].as_array().is_some_and(|files| {
                files
                    .iter()
                    .all(|f| f.as_str().is_some_and(|s| self.root.join(s).is_file()))
            })
        {
            blocks = cached["blocks"].clone();
        } else {
            self.progress("routing", "")?;
            let tmp = tempfile::Builder::new()
                .prefix("root-")
                .tempdir_in(&self.work)?;
            let tmp_path = tmp.path();
            let analysis = &first["analysis"];
            let (text_res, suggest_res, cat_res) = std::thread::scope(|scope| {
                let text_h = (!self.args.no_text_routing)
                    .then(|| scope.spawn(move || routing::text(tmp_path, paths, ids, analysis)));
                let suggest_h = (!self.args.no_suggest_routing).then(|| {
                    scope.spawn(move || routing::suggest(tmp_path, paths, ids, compact_prefixes))
                });
                let cat_h = (!self.args.no_category_lexicon)
                    .then(|| scope.spawn(move || routing::categories(paths)));
                let text_res = text_h
                    .map(|h| {
                        h.join()
                            .map_err(|_| anyhow::anyhow!("text routing panicked"))?
                    })
                    .transpose()?;
                let suggest_res = suggest_h
                    .map(|h| {
                        h.join()
                            .map_err(|_| anyhow::anyhow!("suggest routing panicked"))?
                    })
                    .transpose()?
                    .flatten();
                let cat_res = cat_h
                    .map(|h| {
                        h.join()
                            .map_err(|_| anyhow::anyhow!("category lexicon panicked"))?
                    })
                    .transpose()?;
                Ok::<_, anyhow::Error>((text_res, suggest_res, cat_res))
            })?;
            if let Some(t) = text_res {
                blocks["text_routing"] = t;
            }
            if let Some(s) = suggest_res {
                blocks["suggest_routing"] = s;
            }
            if let Some(c) = cat_res {
                blocks["category_lexicon"] = c;
            }
            let mut files = vec![];
            for prefix in ["text-routing", "authority"] {
                let src = tmp.path().join(prefix);
                if !src.exists() {
                    continue;
                }
                // Hash-named objects coexist with the previous local root until promotion.
                for f in walkdir::WalkDir::new(&src) {
                    let f = f?;
                    if f.file_type().is_file() {
                        let rel = f.path().strip_prefix(tmp.path())?;
                        files.push(rel.to_path_buf());
                        let dest = self.root.join(rel);
                        fs::create_dir_all(dest.parent().unwrap())?;
                        fs::rename(f.path(), dest)?;
                    }
                }
            }
            files.sort();
            save(
                &cache,
                &json!({"identity":key,"blocks":blocks,"files":files}),
            )?;
        }
        root.as_object_mut()
            .unwrap()
            .extend(blocks.as_object().context("bad routing cache")?.clone());
        if v2_shard {
            root["min_rangefind_version"] = json!(rf_search::RANGEFIND_V2_READER);
        } else if compact_shard || (compact_prefixes && root["suggest_routing"].is_object()) {
            root["min_rangefind_version"] = json!(rf_search::COMPACT_READER);
        }
        Ok(root)
    }
    fn execute(&mut self) -> Result<()> {
        let ids = self
            .regions
            .iter()
            .map(|r| id(r).to_string())
            .collect::<Vec<_>>();
        #[cfg(unix)]
        for k in &ids {
            self.recover_promotion(k)?;
        }
        let mut prior = if let Some(store) = &self.store {
            let pair = (
                store.previous("manifest.json")?,
                store.previous("manifest.min.json")?,
            );
            store.verify_coverage(&pair.0, &ids)?;
            store.verify_coverage(&pair.1, &ids)?;
            ensure!(
                pair.0.bytes.is_some() == pair.1.bytes.is_some(),
                "incomplete remote root pair"
            );
            if let (Some(a), Some(b)) = (&pair.0.bytes, &pair.1.bytes) {
                let a: Value = serde_json::from_slice(a)?;
                let b: Value = serde_json::from_slice(b)?;
                ensure!(
                    a["shards"] == b["shards"]
                        && a["total"] == b["total"]
                        && a["built_at"] == b["built_at"],
                    "inconsistent remote root pair"
                );
                status::observe(&mut self.db, &b, &self.root)?;
            }
            Some(pair)
        } else {
            None
        };
        if !self.args.finalize_only {
            self.progress("addresses", "")?;
            ensure!(
                self.args.address_sources.is_file()
                    || (!self.args.reuse_cached
                        && std::env::var_os("ADDRESS_SOURCES_CONFIG").is_none()
                        && !self.args.work.join("address-sources").exists()),
                "configured address source file is missing"
            );
            let mut sources = load(&self.args.address_sources, json!({"sources":[]}))?;
            let signature = digest(&json!([
                "native-v1",
                self.config,
                self.profiles,
                sources,
                self.args.roads_only,
                self.args.regions,
                self.args.no_upload,
                self.args.force_stats
            ]));
            let resume = self.db["session"]["signature"] == signature;
            if self.args.reuse_cached || resume {
                sources["reuseCached"] = json!(true);
            }
            let prepared = if self.args.roads_only {
                Value::Null
            } else {
                rf_addresses::prepare_with_control(
                    &self.args.work,
                    &sources,
                    // Keep partition routing stable for an isolated subset test.
                    self.config["regions"]
                        .as_array()
                        .context("missing source regions")?,
                    &|| self.expired(),
                )?
            };
            let versions = digest(&json!(ids
                .iter()
                .map(|k| &prepared["regions"][k]["identity"])
                .collect::<Vec<_>>()));
            if !resume || self.db["session"]["versions"] != versions {
                self.db["session"] =
                    json!({"signature":signature,"versions":versions,"startedAt":now(),"done":{}});
                self.checkpoint()?;
            }
            let client = Client::builder()
                .timeout(Duration::from_secs(7200))
                .connect_timeout(Duration::from_secs(30))
                .user_agent("osm-rangefind-index/0.1")
                .build()?;
            let workers = self
                .args
                .download_workers
                .map(u64::from)
                .or_else(|| self.config["acquisitionConcurrency"].as_u64())
                .unwrap_or(1)
                .clamp(1, 8) as usize;
            let tasks = self
                .regions
                .iter()
                .filter_map(|r| Task::plan(self, r, &prepared).transpose())
                .collect::<Result<Vec<_>>>()?;
            let live: Value = prior
                .as_ref()
                .and_then(|pair| pair.1.bytes.as_deref())
                .map(serde_json::from_slice)
                .transpose()?
                .unwrap_or(Value::Null);
            let baseline = self.early_baseline(&ids, &live)?;
            let planned: HashSet<_> = tasks.iter().map(Task::id).collect();
            let ready = self
                .regions
                .iter()
                .filter(|r| {
                    baseline.is_some()
                        && !planned.contains(id(r))
                        && self.db["session"]["done"][id(r)] == true
                })
                .cloned()
                .collect();
            self.db["run"]["streamingSearch"] = json!(baseline.is_some());
            let failed = std::sync::Mutex::new(Vec::new());
            let reserve = self.reserve;
            self.db["run"]["downloadWorkers"] = json!(workers);
            eprintln!(
                "[{}] {} regions pending, up to {workers} parallel downloads",
                now(),
                tasks.len()
            );
            if let Some(first) = tasks.first() {
                self.progress("acquiring", first.id())?;
            }
            let group = Workers::new(self);
            group.stream_search(baseline, &mut prior, ready, |search, gate| {
                parallel::schedule(
                    group.args.region_workers,
                    || group.headroom(),
                    |submit| {
                        downloads::stream(
                            tasks,
                            workers,
                            |task, cancel| {
                                task.fetch(&client, &group.budget, reserve, || {
                                    group.check()?;
                                    ensure!(!cancel.load(Ordering::Relaxed), "download cancelled");
                                    Ok(())
                                })
                            },
                            |(r, result)| {
                                group.check()?;
                                let light = result.as_ref().is_ok_and(|ready| {
                                    parallel::light_region(
                                        ready.source.size,
                                        address_records(&prepared, id(&r)),
                                    )
                                });
                                submit((r, result, light), light)
                            },
                        )
                    },
                    |(r, result, light)| {
                        group.check()?;
                        let k = id(&r);
                        let outcome = gate.run(&group, light, || {
                            group.progress("acquiring", k)?;
                            result.and_then(|input| group.region(&r, &prepared, input))
                        });
                        let completed = outcome.is_ok();
                        if let Err(e) = outcome {
                            group.check()?;
                            room(&group.args.work, reserve, 0)?;
                            eprintln!("{k} acquisition failed: {e:#}");
                            let mut failed = failed.lock().unwrap();
                            failed.push(k.to_string());
                            ensure!(
                                failed.len() < 5,
                                "incomplete acquisition: {}",
                                failed.join(", ")
                            );
                        } else {
                            group.lock().db["session"]["done"][k] = json!(true);
                        }
                        group.finish(k)?;
                        if let (true, Some(tx)) = (completed, search) {
                            tx.send(r)
                                .map_err(|_| anyhow::anyhow!("search worker stopped"))?;
                        }
                        Ok(())
                    },
                )
            })?;
            let failed = failed.into_inner().unwrap();
            ensure!(
                failed.is_empty(),
                "incomplete acquisition: {}",
                failed.join(", ")
            );
        }
        self.check()?;
        if self.args.roads_only {
            return self.catalog();
        }
        let inputs: Vec<_> = ids
            .iter()
            .map(|k| (k.to_string(), self.corpus(k)))
            .collect();
        for (k, path) in &inputs {
            ensure!(
                self.db["regions"][k]["corpusKey"].is_string()
                    && path
                        .metadata()
                        .is_ok_and(|m| Some(m.len()) == self.db["regions"][k]["bytes"].as_u64()),
                "incomplete corpus for {k}"
            );
        }
        let (stats_file, stats) = self.score(&inputs)?;
        let stats_key = digest(&stats);
        let regions = self.regions.clone();
        {
            let group = Workers::new(self);
            parallel::schedule(
                group.args.region_workers,
                || group.headroom(),
                |submit| {
                    for region in &regions {
                        group.check()?;
                        let light = parallel::light_shard(&group.lock().db["regions"][id(region)]);
                        submit(region, light)?;
                    }
                    Ok(())
                },
                |region| {
                    group.check()?;
                    group.build(region, &stats_file, &stats_key)?;
                    group.finish(id(region))
                },
            )?;
        }
        // Cross-shard routing uses configured ordinals, never completion order.
        let paths: Vec<_> = ids
            .iter()
            .map(|k| self.root.join("shards").join(k))
            .collect();
        self.check()?;
        let root = self.root_manifest(&paths, &stats, &ids)?;
        self.check()?;
        self.catalog()?;
        self.progress("publishing", "")?;
        let mut discovery = json!({"format":"rangefind-discovery-v1","version":1,"endpoints":{"search":{"href":"../manifest.min.json","format":"rangefind-sharded-v1"},"status":{"href":"../status.json","schemaVersion":1}}});
        if !self.profiles.is_empty() {
            discovery["endpoints"]["routing"] = json!({"href":"../routes/catalog.json","format":"rangefind-route-catalog-v1","graphFormat":"rfroutegraph-v1","profiles":self.profiles});
        }
        let discovery_path = ".well-known/rangefind.json";
        save(&self.root.join(discovery_path), &discovery)?;
        if let (Some(store), Some(pair)) = (&self.store, prior) {
            let inventory = read(&self.work.join("routing.json"))?;
            let files: Vec<String> = serde_json::from_value(inventory["files"].clone())?;
            for (field, prefix) in [
                ("text_routing", "text-routing"),
                ("suggest_routing", "authority"),
            ] {
                if !root[field].is_null() {
                    let keys = files
                        .iter()
                        .filter(|s| s.starts_with(&format!("{prefix}/")))
                        .cloned()
                        .collect::<Vec<_>>();
                    ensure!(!keys.is_empty(), "missing {prefix} objects");
                    store.upload_files(&self.root, prefix, &keys)?;
                }
            }
            store.send(discovery_path, serde_json::to_vec(&discovery)?)?;
            self.check()?;
            store.root(serde_json::to_vec(&root)?, pair)?;
            status::observe(&mut self.db, &root, &self.root)?;
            self.checkpoint()?;
        }
        for name in ["manifest.json", "manifest.min.json"] {
            save(&self.root.join(name), &root)?;
        }
        if Path::new("public/index.html").is_file() {
            let snapshot = json!({"index": {
                "lastPublishedAt": root["built_at"],
                "publishedDocuments": root["total"],
                "publishedShards": root["shards"].as_array().context("missing shards")?.len()
            }});
            let page = status::render_page(&snapshot)?;
            bytes(&self.root.join("index.html"), &page)?;
            if let Some(store) = &self.store {
                store.send("index.html", page)?;
            }
        }
        let inventory = read(&self.work.join("routing.json"))?;
        let current: HashSet<String> = serde_json::from_value(inventory["files"].clone())?;
        let committed = self.work.join("published-files.json");
        let old: Vec<String> = serde_json::from_value(load(&committed, json!([]))?)?;
        for key in old {
            if !current.contains(&key)
                && (key.starts_with("authority/") || key.starts_with("text-routing/"))
                && Path::new(&key)
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
            {
                let file = self.root.join(key);
                if file.is_file() {
                    fs::remove_file(file)?;
                }
            }
        }
        save(&committed, &inventory["files"])?;
        if !self.args.partial
            && !self.expired()
            && self.deadline.is_none_or(|t| {
                t.saturating_duration_since(Instant::now()) > Duration::from_secs(300)
            })
        {
            let inputs = ids
                .iter()
                .map(|k| (k.clone(), self.base(k)))
                .collect::<Vec<_>>();
            if let Err(e) = canada::refresh(&inputs, &root, &self.root, self.store.as_deref()) {
                eprintln!("retaining previous Canada places: {e:#}");
            }
        }
        eprintln!(
            "Completed {} shards, {} documents",
            ids.len(),
            root["total"]
        );
        Ok(())
    }
}

pub fn lexicon(work: &Path, upload: bool, regions: &[String]) -> Result<()> {
    ensure!(
        regions.is_empty() || !upload,
        "cannot publish a partial vocabulary"
    );
    let dir = work.join("public/rangefind");
    let mut manifest = read(&dir.join("manifest.min.json"))?;
    let mut selected = Vec::new();
    let store = upload.then(Store::connect).transpose()?;
    let mut prior = None;
    if let Some(s) = &store {
        let a = s.previous("manifest.json")?;
        let b = s.previous("manifest.min.json")?;
        for value in [&a, &b] {
            let remote: Value =
                serde_json::from_slice(value.bytes.as_deref().context("missing remote manifest")?)?;
            ensure!(remote == manifest, "local and public roots differ");
        }
        prior = Some((a, b));
    }
    let mut seen = HashSet::new();
    for r in manifest["shards"].as_array().context("missing shards")? {
        let k = r["id"].as_str().context("missing id")?;
        ensure!(valid_id(k) && seen.insert(k.to_string()), "invalid shard");
        if !regions.is_empty() && !regions.iter().any(|id| id == k) {
            continue;
        }
        let path = dir.join("shards").join(k);
        let file = path.join("manifest.min.json");
        ensure!(read(&file)?["total"] == r["total"], "stale local shard {k}");
        if let Some(s) = &store {
            let remote = s.previous(&format!("shards/{k}/manifest.min.json"))?;
            ensure!(
                remote.bytes.as_deref() == Some(fs::read(file)?.as_slice()),
                "changed public shard {k}"
            );
        }
        selected.push(path);
    }
    ensure!(
        !selected.is_empty() && regions.iter().all(|k| seen.contains(k)),
        "missing regions"
    );
    let artifact = routing::categories(&selected)?;
    ensure!(
        artifact["types"].as_array().is_some_and(|t| !t.is_empty()),
        "empty vocabulary"
    );
    let stage = work.join("root-refresh");
    if !regions.is_empty() {
        return save(&stage.join("category_lexicon.partial.json"), &artifact);
    }
    manifest["category_lexicon"] = artifact;
    for name in ["manifest.json", "manifest.min.json"] {
        save(&stage.join(name), &manifest)?;
    }
    if let (Some(s), Some(pair)) = (store, prior) {
        s.root(serde_json::to_vec(&manifest)?, pair)?;
        for name in ["manifest.json", "manifest.min.json"] {
            save(&dir.join(name), &manifest)?;
        }
    }
    Ok(())
}

pub fn run(args: &Options) -> Result<()> {
    let config = read(&args.config)?;
    let mut seen = HashSet::new();
    let mut regions = config["regions"]
        .as_array()
        .context("missing regions")?
        .clone();
    for region in &regions {
        let k = region["id"].as_str().context("missing region id")?;
        ensure!(
            valid_id(k) && seen.insert(k.to_string()),
            "unsafe or duplicate region {k}"
        );
        region_box(region)?;
    }
    ensure!(
        args.regions.iter().all(|k| seen.contains(k)),
        "unknown region"
    );
    if args.partial && !args.regions.is_empty() {
        regions.retain(|r| args.regions.iter().any(|s| s == id(r)))
    }
    ensure!(!regions.is_empty(), "no regions");
    let roads = &config["roadIndexes"];
    let profiles: Vec<String> =
        if args.no_road_indexes || roads.is_null() || roads["enabled"] == false {
            vec![]
        } else if roads["profiles"].is_null() {
            vec!["car".into()]
        } else {
            serde_json::from_value(roads["profiles"].clone())?
        };
    ensure!(
        profiles
            .iter()
            .all(|s| matches!(s.as_str(), "car" | "bike" | "foot")),
        "invalid profiles"
    );
    ensure!(
        !args.roads_only || !profiles.is_empty(),
        "no enabled road profiles"
    );
    let work = args.work.join("native-v1");
    let root = args.work.join("public/rangefind");
    fs::create_dir_all(&work)?;
    fs::create_dir_all(&root)?;
    let path = work.join("state.json");
    ensure!(
        !args.partial
            || (!args.work.join("state.json").exists()
                && (!path.exists() || read(&path)?["partial"] == true)),
        "partial builds need an isolated --work"
    );
    let mut db = load(
        &path,
        json!({"schema":1,"regions":{},"partial":args.partial}),
    )?;
    ensure!(
        args.partial || db["partial"] != true,
        "partial working directory"
    );
    if !path.exists() && args.work.join("state.json").is_file() {
        let old = read(&args.work.join("state.json"))?;
        for field in [
            "publishedRoot",
            "rootPublishedAt",
            "roadCatalogPublishedCount",
            "roadCatalogPublishedAt",
        ] {
            db[field] = old[field].clone();
        }
    }
    for entry in fs::read_dir(&work)? {
        let f = entry?;
        if f.file_type()?.is_dir() && f.file_name().to_string_lossy().starts_with("root-") {
            remove(&f.path())?
        }
    }
    ensure!(
        db["schema"] == 1 && db["regions"].is_object(),
        "unknown native state"
    );
    let reserve = std::env::var("INDEX_MIN_FREE_GIB")
        .ok()
        .map(|s| s.parse::<f64>())
        .transpose()?
        .or(config["minFreeGiB"].as_f64())
        .unwrap_or(if args.no_upload { 1. } else { 24. });
    ensure!(reserve.is_finite() && reserve >= 0., "invalid disk reserve");
    let reserve = (reserve * 1073741824.) as u64;
    replication::prepare(&work, &config, reserve)?;
    room(&work, reserve, 0)?;
    let store = if args.no_upload {
        None
    } else {
        Some(Store::connect()?)
    };
    let mut job = Job {
        args,
        config,
        regions,
        profiles,
        work,
        root,
        db,
        store: store.map(std::sync::Arc::new),
        reserve,
        deadline: args.limit()?,
        last_status: None,
    };
    job.db["run"] = json!({"status":"running","startedAt":now(),"pid":std::process::id(),"engine":"rust","regionWorkers":args.region_workers,"activeRegions":{}});
    let result = job.execute();
    let paused = result.as_ref().err().is_some_and(|e| {
        job.expired()
            && e.chain().any(|x| {
                let msg = x.to_string().to_lowercase();
                [
                    "interrupted",
                    "deadline",
                    "cancelled",
                    "canceled",
                    "stopped",
                ]
                .iter()
                .any(|key| msg.contains(key))
            })
    });
    let phase = if result.is_ok() {
        job.db["session"] = Value::Null;
        "complete"
    } else if paused {
        "paused"
    } else {
        "failed"
    };
    job.db["run"]["activeRegions"] = json!({});
    job.db["run"]["status"] = json!(phase);
    job.db["run"]["finishedAt"] = json!(now());
    job.progress(phase, "")?;
    if paused {
        eprintln!("Paused. Resume with the same command.");
        return Ok(());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};

    #[test]
    fn catalog_urls_include_the_region_directory() {
        assert_eq!(geofabrik_url("north-america/us/us-virgin-islands"),
            "https://download.geofabrik.de/north-america/us/us-virgin-islands/us-virgin-islands-latest.osm.pbf");
        assert_eq!(
            geofabrik_url("europe/croatia"),
            "https://download.geofabrik.de/europe/croatia/croatia-latest.osm.pbf"
        );
    }

    #[test]
    fn catalog_preserves_one_portal_directory_per_profile() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let args = Options::parse_from(["osm-indexer"]);
        let mut job = Job {
            args: &args,
            config: json!({}),
            regions: vec![json!({"id":"west","bbox":[45.,-74.,46.,-73.]})],
            profiles: vec!["car".into(), "bike".into(), "foot".into()],
            root: tmp.path().join("public"),
            work: tmp.path().join("native-v1"),
            db: json!({"regions":{"west":{"roadIndexes":{}}}}),
            store: None,
            reserve: 0,
            deadline: None,
            last_status: None,
        };
        for profile in &job.profiles {
            job.db["regions"]["west"]["roadIndexes"][profile] = json!({
                "builtFingerprint":"current",
                "neighbors":[{"id":"east"}],
                "manifest":{"format":"rfroutegraph-v1","portals":{
                    "format":"rfrouteportals-v2","file":format!("{profile}.bin"),
                    "neighbors":{"east":{"count":5}}
                }}
            });
        }
        job.catalog()?;
        let catalog = read(&job.root.join("routes/catalog.json"))?;
        let indexes = catalog["indexes"].as_array().unwrap();
        assert_eq!(indexes.len(), 3);
        for (index, profile) in indexes.iter().zip(&job.profiles) {
            assert_eq!(index["profile"], profile.as_str());
            assert_eq!(index["neighbors"], json!(["east"]));
            assert_eq!(
                index["manifest"],
                job.db["regions"]["west"]["roadIndexes"][profile]["manifest"]
            );
            assert!(index.get("portals").is_none());
        }
        Ok(())
    }

    #[test]
    fn staging_failure_keeps_previous_output() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dest = tmp.path().join("shard");
        save(&dest.join("marker"), &json!(42))?;
        fs::rename(&dest, dest.with_extension("previous"))?;
        assert!(stage(&dest, |d| {
            save(&d.join("marker"), &json!(0))?;
            anyhow::bail!("interrupted")
        })
        .is_err());
        assert_eq!(read(&dest.join("marker"))?, 42);
        assert!(!dest.with_extension("partial").exists());
        Ok(())
    }

    #[test]
    fn parallel_shards_share_checkpoints_and_publish_in_config_order() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut args = Options::parse_from(["osm-indexer", "--region-workers", "2"]);
        args.work = tmp.path().to_owned();
        let mut finalize =
            Options::parse_from(["osm-indexer", "--finalize-only", "--region-workers", "2"]);
        finalize.work = args.work.clone();
        let regions = vec![
            json!({"id":"west","bbox":[45.,-74.,46.,-73.]}),
            json!({"id":"east","bbox":[45.,-73.,46.,-72.]}),
        ];
        let mut job = Job {
            args: &args,
            config: json!({"compactSearchV3":true,"compactSearchV4":true}),
            regions: regions.clone(),
            profiles: vec![],
            root: args.work.join("public"),
            work: args.work.join("native-v1"),
            db: json!({"schema":1,"regions":{},"run":{}}),
            store: Some(std::sync::Arc::new(Store::new(
                std::sync::Arc::new(object_store::memory::InMemory::new()),
                "test",
            )?)),
            reserve: 0,
            deadline: None,
            last_status: None,
        };
        fs::create_dir_all(&job.work)?;
        let mut inputs = Vec::new();
        for r in &regions {
            let k = id(r);
            fs::create_dir_all(job.data(k))?;
            let path = job.pending(k);
            let mut w = GzEncoder::new(File::create(&path)?, Compression::fast());
            for i in 0..10 {
                let doc = json!({"id":format!("{k}/{i}"),"name":k,"search_name":k,"category":"place","type":"city","geo_lat":45.5,"geo_lon":-73.5,"lat":45.5,"lon":-73.5,"prominence":10,"population":10000});
                writeln!(w, "{doc}")?;
            }
            w.finish()?;
            job.db["regions"][k] =
                json!({"pending":true,"corpusKey":k,"docs":10,"bytes":path.metadata()?.len()});
            inputs.push((k.to_string(), path));
        }
        let (stats, summary) = job.score(&inputs)?;
        {
            let group = Workers::new(&mut job);
            parallel::schedule(
                2,
                || true,
                |submit| {
                    submit(&regions[1], true)?;
                    submit(&regions[0], true)
                },
                |r| {
                    group.build(r, &stats, &digest(&summary))?;
                    group.finish(id(r))
                },
            )?;
        }
        let state = read(&job.work.join("state.json"))?;
        assert_eq!(state["run"]["activeRegions"], json!({}));
        for r in &regions {
            let k = id(r);
            let row = &state["regions"][k];
            assert_eq!(row["pending"], false);
            assert_eq!(row["cleaned"], true);
            assert!(row["builtFingerprint"].is_string());
            assert_eq!(row["uploadedFingerprint"], row["builtFingerprint"]);
            assert!(job.base(k).is_file() && !job.pending(k).exists());
            assert!(!job.root.join(format!("shards/{k}/docs/packs")).exists());
        }
        job.args = &finalize;
        job.execute()?;
        let root = read(&job.root.join("manifest.min.json"))?;
        assert_eq!(root["min_rangefind_version"], "2.0.1");
        assert_eq!(root["total"], 20);
        assert_eq!(root["shards"][0]["id"], "west");
        assert_eq!(root["shards"][1]["id"], "east");
        Ok(())
    }

    #[test]
    fn publish_prune_update_and_audit() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut args = Options::parse_from(["osm-indexer", "--finalize-only"]);
        args.work = tmp.path().to_owned();
        let mut active = Options::parse_from(["osm-indexer"]);
        active.work = args.work.clone();
        let region = json!({"id":"quebec","bbox":[45.,-74.,46.,-73.]});
        let mut job = Job {
            args: &active,
            config: json!({}),
            regions: vec![region.clone()],
            profiles: vec![],
            root: args.work.join("public"),
            work: args.work.join("native-v1"),
            db: json!({"schema":1,"regions":{},"run":{}}),
            store: Some(std::sync::Arc::new(Store::new(
                std::sync::Arc::new(object_store::memory::InMemory::new()),
                "test",
            )?)),
            reserve: 0,
            deadline: None,
            last_status: None,
        };
        fs::create_dir_all(job.data("quebec"))?;
        fs::create_dir_all(&job.work)?;
        let shard = job.root.join("shards/quebec");
        for (n, name) in ["Rose", "Lilas"].into_iter().enumerate() {
            job.args = &active;
            let path = job.pending("quebec");
            let mut w = GzEncoder::new(File::create(&path)?, Compression::fast());
            for i in 0..12 {
                let doc = json!({"id":format!("node/{i}"),"name":if i==0{name}else{"Montréal"},"search_name":if i==0{name}else{"Montréal"},"category":"place","type":"city","geo_lat":45.5,"geo_lon":-73.5,"lat":45.5,"lon":-73.5,"prominence":10,"population":10000});
                writeln!(w, "{doc}")?;
            }
            w.finish()?;
            let row = &mut job.db["regions"]["quebec"];
            row["pending"] = json!(true);
            row["corpusKey"] = json!(name);
            row["docs"] = json!(12);
            row["bytes"] = json!(path.metadata()?.len());
            let (stats, summary) = job.score(&[("quebec".into(), path)])?;
            Workers::new(&mut job).build(&region, &stats, &digest(&summary))?;
            assert!(job.base("quebec").exists());
            assert!(!job.pending("quebec").exists());
            assert!(!shard.join("docs/packs").exists());
            assert!(shard.join("docs/id-map.jsonl.gz").exists());
            job.args = &args;
            job.execute()?;
            let store = job.store.as_ref().unwrap();
            assert!(store
                .previous("shards/quebec/_build/types.json")?
                .bytes
                .is_none());
            let root = store.previous("manifest.min.json")?.bytes.unwrap();
            let root = serde_json::from_slice::<Value>(&root)?;
            assert_eq!(root["total"], 12);
            for field in ["wheelchair", "payment_contactless"] {
                assert_eq!(root["facets"][field], json!({}));
            }
            for map in ["docs/id-map.jsonl.gz", "gen-0001/docs/id-map.jsonl.gz"] {
                assert!(store
                    .previous(&format!("shards/quebec/{map}"))?
                    .bytes
                    .is_none());
            }
            if n == 0 {
                let m = read(&shard.join("manifest.min.json"))?;
                assert_eq!(m["local_id_map"], true);
                assert_eq!(m["docs"]["pages"]["numeric_deltas"], "zigzag-i32-e7-v1");
                assert!(m["id_map"].is_null());
                assert!(shard.join("_build/suggest.rfsg.gz").is_file());
                let proof = shard.join("_build/verified.json");
                let id = read(&shard.join("_build/identity.json"))?;
                let mut saved = read(&proof)?;
                saved["marker"] = json!("warm");
                save(&proof, &saved)?;
                assert!(verify::shard(store, &shard, "shards/quebec", &id)?);
                assert_eq!(read(&proof)?, saved);
                saved["at"] = json!(0);
                save(&proof, &saved)?;
                assert!(verify::inspect(store, &shard, "shards/quebec", &id, false)?);
                assert_eq!(read(&proof)?, saved);
                assert!(verify::shard(store, &shard, "shards/quebec", &id)?);
                assert!(read(&proof)?["marker"].is_null());
            }
            let audit = gc::run(
                store,
                "test",
                false,
                7,
                &tmp.path().join("gc.json"),
                &tmp.path().join("report.json"),
            )?;
            assert_eq!(audit["eligibleObjects"], 0);
            if n == 0 {
                assert_eq!(audit["pendingObjects"], 0);
            } else {
                assert!(shard.join("gen-0001/docs/id-map.jsonl.gz").is_file());
                assert_eq!(
                    read(&shard.join("manifest.min.json"))?["generations"]
                        .as_array()
                        .unwrap()
                        .len(),
                    2
                );
            }
        }
        Ok(())
    }
}

//! Spatial routes use the exact coverage fields in schema-3 checkpoints.
//! Each worker writes its own bounded set of gzip fragments. The coordinator
//! appends them in catalog order, journaling offsets before each batch.
use crate::{
    acquire::{job_id, job_stream},
    fingerprint, item, list, now, read_meta,
    records::{read_batch, read_source, Record},
    safe_id, sync_dir, write_meta,
};
use anyhow::{ensure, Context, Result};
use flate2::{write::GzEncoder, Compression};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    thread,
};
use tempfile::TempDir;

const SCHEMA: u64 = 3;
const META: &str = "partitions.meta.json";
const PROGRESS: &str = "partitions.progress.json";
pub(crate) fn file(dir: &Path, id: &str, gzip: bool) -> PathBuf {
    dir.join(format!("{id}.jsonl{}", if gzip { ".gz" } else { "" }))
}

struct Region {
    id: String,
    bounds: [f64; 4],
    countries: Vec<String>,
    subdivisions: Vec<String>,
}
struct Router {
    regions: Vec<Region>,
    cells: Vec<Vec<usize>>,
    identity: String,
}

fn lat_cell(lat: f64) -> usize {
    (((lat + 90.) / 5.) as usize).min(35)
}
fn lon_cell(lon: f64) -> usize {
    (((lon + 180.) / 5.) as usize).min(71)
}
fn codes(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for code in list(v) {
        let s = item(code).to_uppercase();
        if !s.is_empty() && !out.contains(&s) {
            out.push(s)
        }
    }
    out
}

impl Router {
    fn new(raw: &[&Value], s: &Value) -> Result<Self> {
        let mut regions = Vec::new();
        let mut cells = vec![Vec::new(); 36 * 72];
        let mut specs = Vec::new();
        for region in raw {
            if region["bbox"].is_null() {
                continue;
            }
            let id = safe_id(item(&region["id"]))?.to_owned();
            let bounds: [f64; 4] = serde_json::from_value(region["bbox"].clone())?;
            let [south, west, north, east] = bounds;
            ensure!(
                south >= -90.
                    && north <= 90.
                    && south <= north
                    && west.abs() <= 180.
                    && east.abs() <= 180.,
                "Invalid address bounds for {id}"
            );
            let countries = codes(&region["countryCodes"]);
            let subdivisions = codes(&region["subdivisionCodes"]);
            specs.push(json!({"id":id,"bbox":region["bbox"],"countryCodes":countries,"subdivisionCodes":subdivisions}));
            for r in lat_cell(south)..=lat_cell(north) {
                for c in 0..72 {
                    let included = if west <= east {
                        (lon_cell(west)..=lon_cell(east)).contains(&c)
                    } else {
                        c >= lon_cell(west) || c <= lon_cell(east)
                    };
                    if included {
                        cells[r * 72 + c].push(regions.len())
                    }
                }
            }
            regions.push(Region {
                id,
                bounds,
                countries,
                subdivisions,
            });
        }
        ensure!(
            !regions.is_empty(),
            "Spatial partition requires regions with bounding boxes"
        );
        let identity =
            fingerprint(&json!({"schema":SCHEMA,"source":s["identity"],"regions":specs}));
        Ok(Self {
            regions,
            cells,
            identity,
        })
    }

    fn route(&self, record: &Record, matched: &mut Vec<usize>) {
        let Record {
            lat,
            lon,
            country,
            state,
            ..
        } = record;
        matched.clear();
        let cell = lat_cell(*lat) * 72 + lon_cell(*lon);
        for &i in &self.cells[cell] {
            let [s, w, n, e] = self.regions[i].bounds;
            if *lat >= s
                && *lat <= n
                && if w <= e {
                    *lon >= w && *lon <= e
                } else {
                    *lon >= w || *lon <= e
                }
            {
                matched.push(i)
            }
        }
        if matched.len() < 2
            || country.len() != 2
            || !country.bytes().all(|b| b.is_ascii_uppercase())
        {
            return;
        }
        let by_country = |&idx: &usize| self.regions[idx].countries.contains(country);
        if matched.iter().any(by_country) {
            matched.retain(by_country)
        } else if matched
            .iter()
            .any(|&i| self.regions[i].countries.is_empty())
        {
            matched.retain(|&i| self.regions[i].countries.is_empty())
        }
        if matched.len() < 2 || state.is_empty() {
            return;
        }
        let mut subdivision = state.to_uppercase();
        if !subdivision.contains('-') {
            subdivision = format!("{country}-{subdivision}")
        }
        let by_state = |&idx: &usize| self.regions[idx].subdivisions.contains(&subdivision);
        if matched.iter().any(by_state) {
            matched.retain(by_state)
        }
    }
}

#[derive(Serialize, Deserialize, Default, Clone, Copy)]
#[serde(rename_all = "camelCase")]
struct Stats {
    rows_read: u64,
    normalized: u64,
    unmatched: u64,
    writes: u64,
}

struct Fragment {
    dir: TempDir,
    stats: Stats,
    counts: HashMap<String, u64>,
}
struct Partitions<'a> {
    router: &'a Router,
    output: PathBuf,
    writers: HashMap<usize, BufWriter<GzEncoder<BufWriter<File>>>>,
    matches: Vec<usize>,
    counts: Vec<u64>,
    level: u32,
    stats: Stats,
}

impl<'a> Partitions<'a> {
    fn new(s: &Value, router: &'a Router, output: &Path) -> Self {
        Self {
            router,
            output: output.to_owned(),
            writers: HashMap::new(),
            matches: Vec::new(),
            counts: vec![0; router.regions.len()],
            level: s["partitionCompressionLevel"]
                .as_u64()
                .unwrap_or(3)
                .clamp(1, 9) as u32,
            stats: Stats::default(),
        }
    }
    fn receive(&mut self, record: Option<Record>) -> Result<()> {
        self.stats.rows_read += 1;
        let Some(row) = record else { return Ok(()) };
        self.stats.normalized += 1;
        self.router.route(&row, &mut self.matches);
        if self.matches.is_empty() {
            self.stats.unmatched += 1;
            return Ok(());
        }
        for &idx in &self.matches {
            let writer = match self.writers.entry(idx) {
                std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                std::collections::hash_map::Entry::Vacant(v) => {
                    let path = file(&self.output, &self.router.regions[idx].id, true);
                    let dest = BufWriter::with_capacity(64 * 1024, File::create(path)?);
                    v.insert(BufWriter::with_capacity(
                        64 * 1024,
                        GzEncoder::new(dest, Compression::new(self.level)),
                    ))
                }
            };
            serde_json::to_writer(&mut *writer, &row)?;
            writer.write_all(b"\n")?;
            self.stats.writes += 1;
            self.counts[idx] += 1;
        }
        Ok(())
    }
    fn close(self) -> Result<(Stats, HashMap<String, u64>)> {
        for writer in self.writers.into_values() {
            let mut w = writer.into_inner().map_err(|e| e.into_error())?.finish()?;
            w.flush()?;
            w.get_ref().sync_all()?;
        }
        let counts = self
            .counts
            .into_iter()
            .enumerate()
            .filter(|(_, count)| *count > 0)
            .map(|(i, count)| (self.router.regions[i].id.clone(), count))
            .collect();
        Ok((self.stats, counts))
    }
}

fn fragment(
    s: &Value,
    job: &Value,
    router: &Router,
    http: &Client,
    fragments: &Path,
    stop: crate::Control,
) -> Result<Fragment> {
    let attempts = s["downloadAttempts"].as_u64().unwrap_or(3).max(1);
    let run = || -> Result<Fragment> {
        crate::check(stop)?;
        let dir = TempDir::new_in(fragments)?;
        let mut output = Partitions::new(s, router, dir.path());
        let response = job_stream(s, job, http)?;
        read_batch(s, job, response, |r| {
            if output.stats.rows_read.is_multiple_of(1024) {
                crate::check(stop)?;
            }
            output.receive(r)
        })?;
        let (stats, counts) = output.close()?;
        Ok(Fragment { stats, counts, dir })
    };
    for attempt in 1..attempts {
        match run() {
            Ok(value) => return Ok(value),
            Err(error) if stop() => return Err(error),
            Err(error) => eprintln!(
                "OpenAddresses job {} retry after attempt {attempt}: {error}",
                job_id(job)
            ),
        }
    }
    run().with_context(|| format!("Reading OpenAddresses job {}", job_id(job)))
}

fn restore(partial: &Path, progress: &mut Value) -> Result<()> {
    if !progress["pending"].is_object() {
        return Ok(());
    }
    let offsets = progress["pending"]["offsets"]
        .as_object()
        .context("Invalid pending partition journal")?;
    for (rid, raw) in offsets {
        let path = file(partial, safe_id(rid)?, true);
        let offset = raw.as_u64().context("Invalid pending partition offset")?;
        if offset == 0 {
            if path.exists() {
                fs::remove_file(path)?;
            }
        } else {
            let output = OpenOptions::new().write(true).open(path)?;
            ensure!(
                output.metadata()?.len() >= offset,
                "Truncated address partition {rid}"
            );
            output.set_len(offset)?;
            output.sync_all()?;
        }
    }
    progress.as_object_mut().unwrap().remove("pending");
    write_meta(&partial.join(PROGRESS), progress)
}

fn append(partial: &Path, progress: &mut Value, key: &str, fragment: Fragment) -> Result<()> {
    let mut offsets = json!({});
    for id in fragment.counts.keys() {
        let path = file(partial, id, true);
        let offset = if path.exists() {
            path.metadata()?.len()
        } else {
            0
        };
        offsets[id] = json!(offset);
    }
    progress["pending"] = json!({"id":key,"offsets":offsets});
    progress["updatedAt"] = json!(now());
    write_meta(&partial.join(PROGRESS), progress)?;
    for (id, count) in &fragment.counts {
        let mut input = File::open(file(fragment.dir.path(), id, true))?;
        let mut output = OpenOptions::new()
            .create(true)
            .append(true)
            .open(file(partial, id, true))?;
        io::copy(&mut input, &mut output)?;
        output.sync_all()?;
        progress["regions"][id] = json!(progress["regions"][id].as_u64().unwrap_or(0) + count);
    }
    let stats = serde_json::to_value(fragment.stats)?;
    for (k, v) in stats.as_object().unwrap() {
        progress["stats"][k] =
            json!(progress["stats"][k].as_u64().unwrap_or(0) + v.as_u64().unwrap());
    }
    progress.as_object_mut().unwrap().remove("pending");
    progress["completed"]
        .as_array_mut()
        .context("Invalid completion list")?
        .push(json!(key));
    progress["updatedAt"] = json!(now());
    write_meta(&partial.join(PROGRESS), progress)?;
    eprintln!(
        "OpenAddresses checkpoint {} jobs, {} rows durable",
        list(&progress["completed"]).len(),
        progress["stats"]["rowsRead"]
    );
    Ok(())
}

fn batches(
    partial: &Path,
    s: &Value,
    router: &Router,
    jobs: &[Value],
    http: &Client,
    progress: &mut Value,
    stop: crate::Control,
) -> Result<()> {
    // A malformed or unrelated checkpoint must never append the same
    // jobs to existing gzip partitions a second time.
    let saved = progress["completed"]
        .as_array()
        .context("Missing completed address job list")?;
    let completed = saved.iter().map(item).collect::<HashSet<_>>();
    let catalog = jobs.iter().map(job_id).collect::<HashSet<_>>();
    ensure!(
        saved.len() == completed.len() && completed.iter().all(|id| catalog.contains(*id)),
        "Completed address jobs do not match the catalog"
    );
    let completed = completed
        .into_iter()
        .map(str::to_owned)
        .collect::<HashSet<_>>();
    restore(partial, progress)?;
    let fragments = partial.join(".batch-fragments");
    if fragments.exists() {
        fs::remove_dir_all(&fragments)?
    }
    fs::create_dir_all(&fragments)?;
    let mut distinct = HashSet::new();
    let pending = jobs.iter().filter(|j| {
        let key = job_id(j);
        !completed.contains(&key) && distinct.insert(key)
    });
    let concurrency = s["partitionConcurrency"]
        .as_u64()
        .context("Missing partition concurrency")? as usize;
    thread::scope(|scope| -> Result<()> {
        let mut active = VecDeque::new();
        let fragments = &fragments;
        for job in pending {
            crate::check(stop)?;
            active.push_back((
                job_id(job),
                scope.spawn(move || fragment(s, job, router, http, fragments, stop)),
            ));
            if active.len() == concurrency {
                let (key, worker) = active.pop_front().unwrap();
                let part = worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("Partition worker panicked"))??;
                append(partial, progress, &key, part)?;
            }
        }
        for (key, worker) in active {
            let part = worker
                .join()
                .map_err(|_| anyhow::anyhow!("Partition worker panicked"))??;
            append(partial, progress, &key, part)?;
        }
        Ok(())
    })?;
    fs::remove_dir_all(fragments)?;
    Ok(())
}

fn valid(dir: &Path, meta: &Value, router: &Router) -> bool {
    meta["identity"] == router.identity
        && router.regions.iter().all(|r| {
            meta["regions"][&r.id].as_u64().is_some_and(|n| {
                n == 0
                    || file(dir, &r.id, meta["compression"] == "gzip")
                        .metadata()
                        .is_ok_and(|m| m.is_file() && m.len() > 0)
            })
        })
}

pub(crate) fn build(
    root: &Path,
    s: &Value,
    regions: &[&Value],
    jobs: &[Value],
    http: &Client,
    stop: crate::Control,
) -> Result<Value> {
    crate::check(stop)?;
    let router = Router::new(regions, s)?;
    let partial = root.with_extension("partial");
    let old = root.with_extension("previous");
    if old.exists() && !root.exists() {
        fs::rename(&old, root)?
    }
    let prior = read_meta(&root.join(META))?;
    if valid(root, &prior, &router) {
        if old.exists() {
            fs::remove_dir_all(&old)?
        }
        return Ok(prior);
    }
    let progress_path = partial.join(PROGRESS);
    let mut progress = read_meta(&progress_path)?;
    if !progress.is_null() && progress["identity"] == router.identity {
        ensure!(
            valid(&partial, &progress, &router)
                && progress["schemaVersion"] == SCHEMA
                && progress["compression"] == "gzip",
            "Address checkpoint files are missing or incompatible"
        );
    } else {
        if partial.exists() {
            // Do not erase a resumable snapshot because a caller passed
            // a different subset of the regions using this provider.
            ensure!(
                list(&progress["completed"]).is_empty()||progress["source"]!=s["identity"],
                "Address routing changed during a partition. Preserve the existing checkpoint and use the original region list or a separate work directory"
            );
            // The committed partitions remain current until replacement.

            fs::remove_dir_all(&partial)?;
        }
        let counts = router
            .regions
            .iter()
            .map(|r| (r.id.clone(), 0))
            .collect::<HashMap<_, _>>();
        progress = json!({"schemaVersion":SCHEMA,"identity":router.identity,"source":s["identity"],
            "compression":"gzip","completed":[],"regions":counts,"stats":Stats::default(),"updatedAt":now()});
    }
    fs::create_dir_all(&partial)?;
    if !jobs.is_empty() {
        batches(&partial, s, &router, jobs, http, &mut progress, stop)?;
    } else {
        let mut writers = Partitions::new(s, &router, &partial);
        if let Err(error) = read_source(s, |record| {
            if writers.stats.rows_read.is_multiple_of(1024) {
                crate::check(stop)?;
            }
            writers.receive(record)
        }) {
            drop(writers);
            fs::remove_dir_all(&partial)?;
            return Err(error);
        }
        let (stats, counts) = writers.close()?;
        progress["stats"] = serde_json::to_value(stats)?;
        for (id, count) in counts {
            progress["regions"][id] = json!(count)
        }
    }
    let mut meta = progress["stats"].clone();
    for key in [
        "schemaVersion",
        "identity",
        "source",
        "compression",
        "regions",
    ] {
        meta[key] = progress[key].clone()
    }
    meta["builtAt"] = json!(now());
    if !jobs.is_empty() {
        meta["batches"] = json!(list(&progress["completed"]).len())
    }
    write_meta(&partial.join(META), &meta)?;
    if old.exists() {
        fs::remove_dir_all(&old)?
    }
    if root.exists() {
        fs::rename(root, &old)?
    }
    if let Err(error) = fs::rename(&partial, root) {
        if old.exists() {
            fs::rename(&old, root)?
        }
        return Err(error.into());
    }
    sync_dir(root.parent().context("Address partition parent")?)?;
    if old.exists() {
        fs::remove_dir_all(&old)?
    }
    let committed = root.join(PROGRESS);
    if committed.exists() {
        fs::remove_file(committed)?
    }
    Ok(meta)
}

pub(crate) fn routing_identity(source: &Value, regions: &[&Value]) -> Result<String> {
    Ok(Router::new(regions, source)?.identity)
}

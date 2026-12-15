//! Reachability-based garbage collection for content-addressed search and
//! route objects. Only successful apply scans advance the grace period.
use crate::{hash, load, running, save, store::Store};
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use flate2::read::GzDecoder;
use futures::{stream, StreamExt, TryStreamExt};
use md5::{Digest, Md5};
use object_store::{path::Path as Key, ObjectMeta};
use rayon::prelude::*;
use regex::Regex;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        LazyLock,
    },
};

const ROOT: &str = "manifest.min.json";
const CATALOG: &str = "routes/catalog.json";

fn safe(path: &str) -> Result<&str> {
    let relative = path.strip_prefix("./").unwrap_or(path);
    let relative = relative.strip_suffix('/').unwrap_or(relative);
    ensure!(
        !relative.contains(['\\', '?', '#', ':', '%'])
            && relative
                .split('/')
                .all(|part| !matches!(part, "" | "." | "..")),
        "Invalid relative reference: {path}"
    );
    Ok(relative)
}
fn join(dir: &str, name: &str) -> Result<String> {
    let name = safe(name)?;
    Ok(if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    })
}
fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |pair| pair.0)
}
fn immutable(path: &str) -> bool {
    path.ends_with(".bin") || path.ends_with(".bin.gz")
}
fn managed(path: &str) -> bool {
    static ROUTE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^routes/[^/]+/[^/]+/(?:(?:root|names|portals)|(?:objects|top|shards/[0-9]+)/[0-9]+)\.[0-9a-f]{24}\.bin(?:\.gz)?$").unwrap()
    });
    static SEARCH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:\.|/)[0-9a-f]{24}\.bin(?:\.gz)?$").unwrap());
    safe(path).is_ok_and(|s| s == path)
        && match path.split('/').next() {
            Some("routes") => ROUTE.is_match(path),
            Some("shards" | "authority" | "text-routing") => SEARCH.is_match(path),
            _ => false,
        }
}

#[derive(Default)]
struct Protected {
    exact: HashSet<String>,
    names: HashSet<String>,
    dirs: HashSet<String>,
}
impl Protected {
    fn merge(&mut self, other: Self) {
        self.exact.extend(other.exact);
        self.names.extend(other.names);
        self.dirs.extend(other.dirs);
    }

    fn contains(&self, path: &str) -> bool {
        // Segment and doc-value manifests contain binary references which
        // cannot be discovered by traversing the public JSON manifests.
        path.contains("/segments/")
            || path.contains("/doc-values/checksums.")
            || self.exact.contains(path)
            || self.names.contains(path.rsplit('/').next().unwrap_or(""))
            || path
                .match_indices('/')
                .any(|(i, _)| self.dirs.contains(&path[..i]))
    }

    fn visit(&mut self, base: &str, key: &str, value: &Value) -> Result<()> {
        match value {
            Value::String(s) if immutable(s) => {
                let name = safe(s)?;
                self.names
                    .insert(name.rsplit('/').next().unwrap().to_owned());
                if name.contains('/') {
                    self.exact.insert(join(base, name)?);
                }
            }
            Value::String(s) if (key == "pages" || key.ends_with("_path")) && s.ends_with('/') => {
                self.dirs.insert(join(base, s)?);
            }
            Value::Array(items) => {
                for item in items {
                    self.visit(base, key, item)?;
                }
            }
            Value::Object(map) => {
                // Lexicon roots contain the actual list of hot prefix packs.
                if value["hot_prefixes"].as_u64().unwrap_or_default() > 0 {
                    let root = value["directory"]["file"]
                        .as_str()
                        .or_else(|| value["root"]["file"].as_str())
                        .context("Cannot locate hot prefix namespace")?;
                    self.dirs.insert(join(parent(&join(base, root)?), "hot")?);
                }
                for (k, v) in map {
                    self.visit(base, k, v)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn generation_path(base: &str, generation: &Value) -> Result<String> {
    ensure!(
        generation.is_object()
            && (generation["path"].is_null() || generation["path"].is_string())
            && (generation["manifest"].is_null() || generation["manifest"].is_string()),
        "Malformed generation reference"
    );
    if let Some(path) = crate::pipeline::shared::pinned(base, generation)? {
        return Ok(path);
    }
    let dir = generation["path"].as_str().unwrap_or("");
    let name = safe(generation["manifest"].as_str().unwrap_or(ROOT))?;
    if dir.is_empty() {
        return join(base, name);
    }
    let dir = safe(dir)?;
    if name.starts_with(&format!("{dir}/")) {
        join(base, name)
    } else {
        join(&join(base, dir)?, name)
    }
}

#[derive(Default)]
struct Inventory {
    count: u64,
    objects: HashMap<String, ObjectMeta>,
    etags: HashMap<String, String>,
    cache: Option<PathBuf>,
    cache_hits: AtomicUsize,
}

fn list(store: &Store, prefix: &str) -> Result<Inventory> {
    store.rt.block_on(async {
        let mut listing = store
            .backend
            .list((!prefix.is_empty()).then_some(&store.prefix));
        let mut inventory = Inventory::default();
        while let Some(item) = listing.try_next().await? {
            running()?;
            let path = item
                .location
                .as_ref()
                .strip_prefix(prefix)
                .context("Object outside configured prefix")?;
            inventory.count += 1;
            if immutable(path) {
                ensure!(
                    inventory.objects.insert(path.to_owned(), item).is_none(),
                    "Duplicate object in inventory"
                );
            } else if path.ends_with(".json") {
                if let Some(etag) = item.e_tag {
                    inventory.etags.insert(path.to_owned(), etag);
                }
            }
        }
        Ok(inventory)
    })
}
fn read(store: &Store, path: &str) -> Result<Vec<u8>> {
    running()?;
    store
        .previous(path)?
        .bytes
        .with_context(|| format!("Missing object {path}"))
}
fn manifest(store: &Store, inventory: &Inventory, path: &str) -> Result<Value> {
    ensure!(
        safe(path)? == path && path.starts_with("shards/") && path.ends_with(".json"),
        "Invalid search manifest path {path}"
    );
    // Local cleanup keeps these manifests. A single-part R2 ETag can
    // validate them against this exact listing, saving a remote GET.
    // Skip multipart hashes and always read public roots from the store.
    running()?;
    if let (Some(base), Some(etag)) = (&inventory.cache, inventory.etags.get(path)) {
        if let Some(tag) = etag
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            let file = base.join(path);
            if file.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
                let bytes = std::fs::read(file)?;
                if hex::encode(Md5::digest(&bytes)) == tag {
                    inventory.cache_hits.fetch_add(1, Ordering::Relaxed);
                    return serde_json::from_slice(&bytes)
                        .with_context(|| format!("Invalid cached manifest {path}"));
                }
            }
        }
    }
    serde_json::from_slice(&read(store, path)?).with_context(|| format!("Invalid manifest {path}"))
}
fn search(
    store: &Store,
    inventory: &Inventory,
    path: &str,
    nested: bool,
    protected: &mut Protected,
) -> Result<()> {
    let compact = manifest(store, inventory, path)?;
    ensure!(
        compact["engine"] == "rangefind" && compact["version"] == 1,
        "Invalid search manifest {path}"
    );
    ensure!(
        compact["lazy_manifests"].is_null() || compact["lazy_manifests"].is_object(),
        "Malformed lazy manifests {path}"
    );
    ensure!(
        compact["lazy_manifests"]["full"].is_null()
            || compact["lazy_manifests"]["full"].is_string(),
        "Malformed full manifest location {path}"
    );
    let base = parent(path);
    protected.visit(base, "", &compact)?;
    if let Some(generations) = compact.get("generations") {
        let rows = generations.as_array().context("Malformed generations")?;
        ensure!(!nested && !rows.is_empty(), "Invalid generations in {path}");
        let mut seen = HashSet::new();
        for row in rows {
            let child = generation_path(base, row)?;
            ensure!(
                child != path && seen.insert(child.clone()),
                "Duplicate or recursive generation {child}"
            );
            search(store, inventory, &child, true, protected)?;
        }
        return Ok(());
    }
    let full_path = path
        .strip_suffix(".min.json")
        .map(|stem| format!("{stem}.json"))
        .unwrap_or_else(|| path.to_owned());
    let full = if full_path == path {
        None
    } else {
        Some(manifest(store, inventory, &full_path)?)
    };
    let table = full.as_ref().unwrap_or(&compact);
    ensure!(
        table["object_store"]["pack_table"].is_object()
            && table["built_at"].is_string()
            && table["built_at"] == compact["built_at"]
            && table["total"].is_u64()
            && table["total"] == compact["total"],
        "Incomplete or inconsistent full manifest {full_path}"
    );
    for (lazy, group) in [
        ("doc_values", "docValues"),
        ("doc_values_v2", "docValues"),
        ("doc_value_sorted", "docValueSorted"),
        ("filter_bitmaps", "filterBitmaps"),
        ("facet_dictionaries", "facets"),
    ] {
        if !compact["lazy_manifests"][lazy].is_null() && compact["lazy_manifests"][lazy] != false {
            ensure!(
                table["object_store"]["pack_table"][group].is_array(),
                "Missing {group} pack table in {full_path}"
            );
        }
    }
    if full.is_some() {
        protected.visit(base, "", table)?;
    }
    drop(full);
    if let Some(name) = compact["lazy_manifests"]["full"].as_str() {
        let lazy = join(base, name)?;
        let identical = inventory
            .etags
            .get(&lazy)
            .is_some_and(|tag| Some(tag) == inventory.etags.get(&full_path));
        if lazy != full_path && (!identical || parent(&lazy) != base) {
            let extra = manifest(store, inventory, &lazy)?;
            ensure!(
                extra["object_store"]["pack_table"].is_object(),
                "Incomplete lazy manifest {lazy}"
            );
            protected.visit(parent(&lazy), "", &extra)?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn assert_reachable(store: &Store, root: &str, shards: &[&str]) -> Result<()> {
    let mut protected = Protected::default();
    search(
        store,
        &Inventory::default(),
        &format!("{root}/{ROOT}"),
        false,
        &mut protected,
    )?;
    for prefix in shards {
        for file in store.inventory(prefix)?.keys().filter(|k| immutable(k)) {
            let key = format!("{prefix}/{file}");
            ensure!(protected.contains(&key), "unprotected live pack {key}");
        }
    }
    Ok(())
}

// The RFRT directory is the only authority on live pack names. Validate
// the complete record including all pack indices before narrowing a prefix.
struct Root<'a>(&'a [u8]);
impl<'a> Root<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (prefix, rest) = self.0.split_at_checked(n).context("Truncated RFRT root")?;
        self.0 = rest;
        Ok(prefix)
    }
    fn v(&mut self) -> Result<usize> {
        let mut value = 0u64;
        for shift in (0..63).step_by(7) {
            let b = self.take(1)?[0];
            value |= u64::from(b & 127) << shift;
            if b < 128 {
                return Ok(usize::try_from(value)?);
            }
        }
        bail!("Invalid RFRT integer")
    }
    fn string(&mut self) -> Result<&'a str> {
        let size = self.v()?;
        Ok(std::str::from_utf8(self.take(size)?)?)
    }
    fn skip(&mut self, size: usize) -> Result<()> {
        for _ in 0..size {
            self.v()?;
        }
        Ok(())
    }
    fn table(&mut self, numbers: usize, strings: usize) -> Result<()> {
        for _ in 0..self.v()? {
            self.skip(numbers)?;
            for _ in 0..strings {
                self.string()?;
            }
        }
        Ok(())
    }
    fn pointers(&mut self, packs: &[usize], shard: usize, count: usize) -> Result<()> {
        let size = *packs.get(shard).context("Invalid RFRT shard")?;
        for _ in 0..count {
            ensure!(self.v()? < size, "Invalid RFRT pack");
            self.skip(3)?;
            self.take(32)?;
        }
        Ok(())
    }
    fn files(mut self, index: &Value) -> Result<Option<Vec<String>>> {
        let manifest = &index["manifest"];
        ensure!(self.take(4)? == b"RFRT", "Invalid route graph root");
        let version = self.v()?;
        if !matches!(version, 11 | 12) {
            return Ok(None);
        }
        ensure!(self.string()? == "rfroutegraph-v1", "Invalid route format");
        self.string()?; // source hash
        let nodes = self.v()?;
        let edges = self.v()?;
        self.table(1, 0)?; // fanouts
        let profile = self.string()?;
        if manifest["nodes"] != nodes || manifest["edges"] != edges || index["profile"] != profile {
            return Ok(None);
        }
        self.table(0, 1)?; // classes
        self.table(6, 0)?; // conditional limits
        self.table(0, 5)?; // signs
        self.table(4, 0)?; // physical limits
        self.table(1, 1)?; // charges
        self.table(0, 1)?; // lane signs
        self.table(5, 0)?; // turn restrictions
        let buckets = self.v()?;
        ensure!(buckets > 0, "No RFRT weight buckets");
        for _ in 0..buckets {
            self.string()?;
            let len = self
                .v()?
                .checked_mul(3)
                .context("Invalid bucket schedule")?;
            self.take(len)?;
            self.table(1, 0)?;
        }
        let shards = self.v()?;
        if shards < 2 || manifest["shards"] != shards - 1 {
            return Ok(None);
        }
        let mut files = Vec::new();
        let mut packs = Vec::new();
        for _ in 0..shards {
            self.string()?; // shard id
            let dir = safe(self.string()?)?;
            let count = self.v()?;
            packs.push(count);
            for _ in 0..count {
                let name = self.string()?;
                ensure!(!name.contains('/'), "Invalid pack filename");
                files.push(join(dir, name)?);
            }
        }
        let leaves = self.v()?;
        ensure!(leaves > 0, "Empty RFRT directory");
        for _ in 0..leaves {
            self.skip(6)?;
            let shard = self.v()?;
            self.pointers(&packs, shard, 2)?;
        }
        for _ in 0..self.v()? {
            for _ in 0..self.v()? {
                self.skip(2)?;
                let shard = self.v()?;
                self.pointers(&packs, shard, buckets)?;
            }
        }
        let mode = if version == 12 { self.v()? } else { 0 };
        let top = self.v()?;
        match mode {
            0 => self.pointers(&packs, top, buckets)?,
            1 => {
                for _ in 0..self.v()? {
                    self.skip(2)?;
                    self.pointers(&packs, top, buckets)?;
                }
            }
            _ => bail!("Unknown route overlay mode"),
        }
        files.push(self.string()?.to_owned());
        ensure!(self.0.is_empty(), "Trailing RFRT data");
        Ok(Some(files))
    }
}

fn road(store: &Store, index: &Value) -> Result<(Protected, bool)> {
    let base = safe(index["base"].as_str().context("Missing route prefix")?)?;
    ensure!(
        base.starts_with("routes/") && base.split('/').count() == 3,
        "Invalid route prefix {base}"
    );
    let manifest = &index["manifest"];
    let mut live = Protected::default();
    live.dirs.insert(base.to_owned());
    let root = manifest["root"].as_str().unwrap_or("");
    static NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^root\.[0-9a-f]{24}\.bin\.gz$").unwrap());
    if manifest["format"] != "rfroutegraph-v1" || !NAME.is_match(root) {
        return Ok((live, false));
    }
    let remote: Value = serde_json::from_slice(&read(store, &join(base, "manifest.json")?)?)?;
    let Some(portals) = manifest["portals"]["file"].as_str() else {
        return Ok((live, false));
    };
    if remote["root"] != root || remote["portals"]["file"] != portals {
        return Ok((live, false));
    }
    let bytes = read(store, &join(base, root)?)?;
    ensure!(
        hash(&bytes)[..24] == root[5..29],
        "Invalid route checksum {base}"
    );
    let mut decoded = Vec::new();
    const MAX: u64 = 256 * 1024 * 1024;
    GzDecoder::new(&bytes[..])
        .take(MAX + 1)
        .read_to_end(&mut decoded)?;
    ensure!(decoded.len() <= MAX as usize, "Route root too large {base}");
    let Some(mut files) = Root(&decoded).files(index)? else {
        return Ok((live, false));
    };
    files.extend([root.to_owned(), portals.to_owned()]);
    if let Some(file) = index["portals"]["file"].as_str() {
        files.push(file.to_owned());
    }
    for file in files {
        ensure!(
            safe(&file)? == file && immutable(&file),
            "Invalid route file {file}"
        );
        live.exact.insert(join(base, &file)?);
    }
    live.dirs.remove(base);
    Ok((live, true))
}

struct Publication {
    root: Vec<u8>,
    catalog: Option<Vec<u8>>,
    digest: String,
}
impl Publication {
    fn read(store: &Store) -> Result<Self> {
        use sha2::{Digest, Sha256};
        let root = read(store, ROOT)?;
        let catalog = store.previous(CATALOG)?.bytes;
        let digest = hex::encode(
            Sha256::new()
                .chain_update(&root)
                .chain_update(b"\n")
                .chain_update(catalog.as_deref().unwrap_or_default())
                .finalize(),
        );
        Ok(Self {
            root,
            catalog,
            digest,
        })
    }
    fn unchanged(&self, store: &Store) -> Result<()> {
        ensure!(
            Self::read(store)?.digest == self.digest,
            "Published roots changed during GC"
        );
        Ok(())
    }

    fn resolve(&self, store: &Store, inventory: &Inventory) -> Result<(Protected, usize, usize)> {
        let mut live = Protected::default();
        let root: Value = serde_json::from_slice(&self.root)?;
        let shards = root["shards"].as_array().context("Missing search shards")?;
        ensure!(
            root["format"] == "rangefind-sharded-v1" && !shards.is_empty(),
            "Invalid or empty search root"
        );
        live.visit("", "", &root)?;
        let mut paths = HashSet::new();
        let mut ids = HashSet::new();
        for shard in shards {
            let id = shard["id"].as_str().context("Missing shard id")?;
            ensure!(
                !id.is_empty() && !id.contains('/') && ids.insert(id),
                "Invalid or duplicate shard id"
            );
            ensure!(
                (shard["path"].is_null() || shard["path"].is_string())
                    && (shard["manifest"].is_null() || shard["manifest"].is_string()),
                "Invalid shard reference {id}"
            );
            let default = format!("shards/{id}");
            let base = safe(shard["path"].as_str().unwrap_or(&default))?;
            let path = join(base, shard["manifest"].as_str().unwrap_or(ROOT))?;
            ensure!(paths.insert(path), "Duplicate shard path");
        }
        // Full search manifests may be hundreds of MB. Keep only two in
        // flight and merge their references before fetching another pair.
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
        let paths: Vec<_> = paths.into_iter().collect();
        for batch in paths.chunks(2) {
            let sets = pool.install(|| {
                batch
                    .par_iter()
                    .map(|path| {
                        let mut refs = Protected::default();
                        search(store, inventory, path, false, &mut refs)?;
                        Ok(refs)
                    })
                    .collect::<Result<Vec<_>>>()
            })?;
            for refs in sets {
                live.merge(refs);
            }
        }
        let mut resolved = 0;
        if let Some(data) = &self.catalog {
            let catalog: Value = serde_json::from_slice(data)?;
            let indexes = catalog["indexes"]
                .as_array()
                .context("Missing road indexes")?;
            ensure!(
                catalog["format"] == "rangefind-route-catalog-v1" && !indexes.is_empty(),
                "Invalid or empty road catalog"
            );
            let mut seen = HashSet::new();
            for index in indexes {
                let base = safe(index["base"].as_str().context("Missing road prefix")?)?;
                ensure!(seen.insert(base), "Duplicate road prefix {base}");
            }
            let workers = rayon::ThreadPoolBuilder::new().num_threads(6).build()?;
            for batch in indexes.chunks(24) {
                let sets = workers.install(|| {
                    batch
                        .par_iter()
                        .map(|idx| road(store, idx))
                        .collect::<Result<Vec<_>>>()
                })?;
                for (refs, ok) in sets {
                    live.merge(refs);
                    resolved += usize::from(ok);
                }
            }
        } else {
            live.dirs.insert("routes".to_owned());
        }
        Ok((live, shards.len(), resolved))
    }
}

#[derive(Default)]
struct Plan {
    candidates: serde_json::Map<String, Value>,
    eligible: Vec<String>,
    immutable_objects: u64,
    immutable_bytes: u64,
    protected_objects: u64,
    protected_bytes: u64,
    pending_bytes: u64,
    pending_road_bytes: u64,
    eligible_bytes: u64,
}

fn plan(
    inventory: &Inventory,
    refs: &Protected,
    previous: &Value,
    now: DateTime<Utc>,
    days: u64,
    road_days: u64,
) -> Plan {
    let timestamp = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut plan = Plan::default();
    for (key, item) in &inventory.objects {
        plan.immutable_objects += 1;
        plan.immutable_bytes += item.size;
        if !managed(key) || refs.contains(key) || item.e_tag.as_deref().is_none_or(str::is_empty) {
            plan.protected_objects += 1;
            plan.protected_bytes += item.size;
            continue;
        }
        let old = &previous[key];
        let modified = item
            .last_modified
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let unchanged = old["modTime"] == modified
            && old["size"] == item.size
            && old["etag"].as_str() == item.e_tag.as_deref();
        let first = old["firstSeenAt"]
            .as_str()
            .filter(|_| unchanged)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|v| v.with_timezone(&Utc))
            .filter(|v| *v <= now && v.timestamp_millis() >= item.last_modified.timestamp_millis())
            .unwrap_or(now);
        plan.candidates.insert(
            key.clone(),
            json!({
                "firstSeenAt": first.to_rfc3339_opts(SecondsFormat::Millis,true),
                "lastSeenAt":timestamp,"modTime":modified,"size":item.size,"etag":item.e_tag,
            }),
        );
        let road = key.starts_with("routes/");
        let grace = if road { road_days.max(days) } else { days };
        if now.signed_duration_since(first).num_days() as u64 >= grace {
            plan.eligible.push(key.clone());
            plan.eligible_bytes += item.size;
        } else {
            plan.pending_bytes += item.size;
            if road {
                plan.pending_road_bytes += item.size;
            }
        }
    }
    plan
}

fn delete(
    store: &Store,
    publication: &Publication,
    inventory: &Inventory,
    paths: &[String],
) -> Result<()> {
    for batch in paths.chunks(1000) {
        running()?;
        let mut keys = Vec::with_capacity(batch.len());
        for path in batch {
            let key = store.key(path)?;
            ensure!(
                key == inventory.objects[path].location,
                "Refusing normalized deletion path"
            );
            keys.push(key);
        }
        // The object store has no atomic multi-delete with per-key
        // preconditions. Revalidate identities and publication under the
        // indexer's exclusive lock immediately before every delete batch.
        store.rt.block_on(async {
            stream::iter(batch.iter().zip(&keys).map(Ok::<_, anyhow::Error>))
                .try_for_each_concurrent(8, |(path, key)| async move {
                    let original = &inventory.objects[path];
                    let current = store.backend.head(key).await?;
                    ensure!(
                        current.last_modified.timestamp() == original.last_modified.timestamp()
                            && current.e_tag == original.e_tag
                            && current.size == original.size,
                        "Object changed during GC: {path}"
                    );
                    Ok(())
                })
                .await
        })?;
        publication.unchanged(store)?;
        running()?;
        let count = keys.len();
        let deleted = store.rt.block_on(
            store
                .backend
                .delete_stream(stream::iter(keys.into_iter().map(Ok)).boxed())
                .try_collect::<Vec<Key>>(),
        )?;
        ensure!(
            deleted.len() == count,
            "Object store reported a partial delete"
        );
    }
    Ok(())
}

pub(crate) fn run(
    store: &Store,
    bucket: &str,
    apply: bool,
    grace_days: u64,
    state: &Path,
    report: &Path,
) -> Result<Value> {
    ensure!(grace_days >= 7, "--grace-days must be at least 7");
    ensure!(
        state != report && !bucket.is_empty(),
        "Invalid state/report paths or bucket"
    );
    let road_days = match std::env::var("ROAD_OBJECT_PRUNE_GRACE_DAYS") {
        Ok(s) if !s.is_empty() => grace_days.max(
            s.parse::<u64>()
                .context("Invalid ROAD_OBJECT_PRUNE_GRACE_DAYS")?,
        ),
        _ => grace_days,
    };
    run_at(
        store,
        bucket,
        apply,
        (grace_days, road_days),
        state,
        report,
        Utc::now(),
    )
}
fn run_at(
    store: &Store,
    bucket: &str,
    apply: bool,
    (grace_days, road_days): (u64, u64),
    state: &Path,
    report: &Path,
    now: DateTime<Utc>,
) -> Result<Value> {
    let timestamp = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    let prefix = if store.prefix.as_ref().is_empty() {
        String::new()
    } else {
        format!("{}/", store.prefix)
    };
    let publication = Publication::read(store)?;
    let mut inventory = list(store, &prefix)?;
    inventory.cache = state.parent().map(|work| work.join("public/rangefind"));
    publication.unchanged(store)?;
    let (mut refs, shards, resolved) = publication.resolve(store, &inventory)?;
    // During a paused run these packs have no live manifest yet. The next
    // successful activation clears the marker and normal grace rules resume.
    if let Some(work) = state.parent() {
        let db = load(&work.join("native-v1/state.json"), Value::Null)?;
        for (k, row) in db["regions"].as_object().into_iter().flatten() {
            if row["stagedFingerprint"].is_string() && crate::valid_id(k) {
                refs.dirs.insert(format!("shards/{k}"));
                if k == "united-kingdom" {
                    // The pinned base can outlive the current GB generation.
                    refs.dirs.insert(crate::pipeline::shared::OWNER.into());
                }
            }
        }
    }
    let prior = load(state, Value::Null)?;
    let previous =
        if prior["version"] == 2 && prior["bucket"] == bucket && prior["prefix"] == prefix {
            &prior["candidates"]
        } else {
            &Value::Null
        };
    let plan = plan(&inventory, &refs, previous, now, grace_days, road_days);
    drop(prior);
    drop(refs);
    let mut result = json!({
        "version":1,"scannedAt":timestamp,"mode":if apply {"apply"} else {"dry-run"},
        "graceDays":grace_days,"roadGraceDays":road_days,"bucket":bucket,"prefix":prefix,
        "rootHash":publication.digest,"shards":shards,"resolvedRoads":resolved,
        "listedObjects":inventory.count,"immutableObjects":plan.immutable_objects,
        "immutableBytes":plan.immutable_bytes,"protectedObjects":plan.protected_objects,
        "protectedBytes":plan.protected_bytes,"pendingObjects":plan.candidates.len()-plan.eligible.len(),
        "pendingBytes":plan.pending_bytes,"pendingRoadBytes":plan.pending_road_bytes,
        "eligibleObjects":plan.eligible.len(),"eligibleBytes":plan.eligible_bytes,
        "deletedObjects":0,"deletedBytes":0,"cachedManifests":inventory.cache_hits.load(Ordering::Relaxed),
    });
    publication.unchanged(store)?;
    if apply {
        let mut updated =
            json!({"version":2,"bucket":bucket,"prefix":prefix,"updatedAt":timestamp});
        updated["candidates"] = Value::Object(plan.candidates);
        save(state, &updated)?;
        delete(store, &publication, &inventory, &plan.eligible)?;
        let candidates = updated["candidates"]
            .as_object_mut()
            .context("Invalid candidate map")?;
        for key in &plan.eligible {
            candidates.swap_remove(key);
        }
        if !plan.eligible.is_empty() {
            save(state, &updated)?;
        }
        result["deletedObjects"] = json!(plan.eligible.len());
        result["deletedBytes"] = json!(plan.eligible_bytes);
    }
    save(report, &result)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use object_store::memory::InMemory;
    use std::sync::Arc;

    const LIVE: &str = "docs.aaaaaaaaaaaaaaaaaaaaaaaa.bin.gz";
    const OLD: &str = "shards/q/docs/old.bbbbbbbbbbbbbbbbbbbbbbbb.bin";
    const ROAD: &str = "routes/car/q/objects/0000.aaaaaaaaaaaaaaaaaaaaaaaa.bin.gz";
    const COMPACT: &str = "shards/q/manifest.min.json";
    const FULL: &str = "shards/q/manifest.json";

    fn put(store: &Store, path: &str, value: Value) -> Result<()> {
        store.send(path, serde_json::to_vec(&value)?)
    }
    fn compact() -> Value {
        json!({"engine":"rangefind","version":1,"total":1,"built_at":"2026-01-01","lazy_manifests":{"doc_values":"doc-values/manifest.json.gz"}})
    }
    fn fixture() -> Result<Store> {
        let store = Store::new(Arc::new(InMemory::new()), "test")?;
        put(
            &store,
            ROOT,
            json!({"format":"rangefind-sharded-v1","shards":[{"id":"q"}]}),
        )?;
        let mut manifest = compact();
        put(&store, COMPACT, manifest.clone())?;
        manifest["object_store"] = json!({"pack_table":{"docValues":[LIVE]}});
        put(&store, FULL, manifest)?;
        for key in [
            &format!("shards/q/docs/{LIVE}"),
            OLD,
            ROAD,
            "authority/hot/static.bin",
            "uploads/old.bbbbbbbbbbbbbbbbbbbbbbbb.bin",
            "shards/q/segments/obsolete.aaaaaaaaaaaaaaaaaaaaaaaa.bin",
            "shards/q/doc-values/checksums.aaaaaaaaaaaaaaaaaaaaaaaa.bin",
        ] {
            store.send(key, vec![1, 2, 3])?;
        }
        Ok(store)
    }

    #[test]
    fn dry_run_and_apply_respect_identity_scope_and_grace_period() -> Result<()> {
        let store = fixture()?;
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state.json");
        let report = tmp.path().join("report.json");
        let now = Utc::now();
        let scan = |day, apply| {
            run_at(
                &store,
                "bucket",
                apply,
                (7, 10),
                &state,
                &report,
                now + Duration::days(day),
            )
        };
        assert!(run(&store, "bucket", true, 6, &state, &report).is_err());
        let dry = scan(0, false)?;
        assert!(!state.exists());
        assert_eq!(dry["pendingObjects"], 1);
        assert_eq!(dry["protectedObjects"], 6);
        assert_eq!(scan(0, true)?["deletedObjects"], 0);
        let saved = crate::read(&state)?;
        assert_eq!(saved["prefix"], "test/");
        assert_eq!(saved["version"], 2);
        assert_eq!(saved["candidates"][OLD]["size"], 3);
        assert_eq!(scan(6, true)?["eligibleObjects"], 0);
        assert_eq!(scan(7, false)?["eligibleObjects"], 1);
        assert!(store.previous(OLD)?.bytes.is_some());
        // Same size, new version. An ETag change restarts the grace period.
        store.send(OLD, vec![9, 8, 7])?;
        assert_eq!(scan(8, true)?["eligibleObjects"], 0);
        let other = run_at(
            &store,
            "another-bucket",
            false,
            (7, 10),
            &state,
            &report,
            now + Duration::days(15),
        )?;
        assert_eq!(other["eligibleObjects"], 0);
        assert_eq!(scan(15, true)?["deletedBytes"], 3);
        assert!(store.previous(OLD)?.bytes.is_none());
        assert!(store.previous(ROAD)?.bytes.is_some());
        assert_eq!(crate::read(&state)?["candidates"], json!({}));
        Ok(())
    }

    #[test]
    fn staged_packs_are_protected_across_a_paused_run() -> Result<()> {
        let store = fixture()?;
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state.json");
        let report = tmp.path().join("report.json");
        let db = tmp.path().join("native-v1/state.json");
        let now = Utc::now();
        let scan = |day| {
            run_at(
                &store,
                "bucket",
                true,
                (7, 7),
                &state,
                &report,
                now + Duration::days(day),
            )
        };
        assert_eq!(scan(0)?["pendingObjects"], 1);
        crate::save(
            &db,
            &json!({"regions":{"q":{"stagedFingerprint":"building"}}}),
        )?;
        assert_eq!(scan(9)?["pendingObjects"], 0);
        assert!(store.previous(OLD)?.bytes.is_some());
        crate::save(&db, &json!({"regions":{"q":{"stagedFingerprint":null}}}))?;
        assert_eq!(scan(10)?["pendingObjects"], 1);
        assert_eq!(scan(18)?["deletedObjects"], 1);
        Ok(())
    }

    #[test]
    fn malformed_publication_never_advances_candidate_state() -> Result<()> {
        let store = fixture()?;
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let report = tmp.path().join("report");
        let scan = || run(&store, "bucket", true, 7, &state, &report);
        let full = read(&store, FULL)?;
        put(&store, FULL, compact())?;
        assert!(scan().is_err());
        store.send(FULL, full)?;
        put(
            &store,
            ROOT,
            json!({"format":"rangefind-sharded-v1","shards":[]}),
        )?;
        assert!(scan().is_err());
        put(
            &store,
            ROOT,
            json!({"format":"rangefind-sharded-v1","shards":[{"id":"../other"}]}),
        )?;
        assert!(scan().is_err());
        put(
            &store,
            ROOT,
            json!({"format":"rangefind-sharded-v1","shards":[{"id":"q"},{"id":"q"}]}),
        )?;
        assert!(scan().is_err());
        assert!(!state.exists());
        Ok(())
    }

    // Exercise the real shard writer and generation manifests. Every
    // binary emitted for a live shard must be reachable through GC.
    #[test]
    fn generated_search_packs_survive_collection() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = |name: &str| tmp.path().join(name);
        let mut docs: Vec<_>=(0..128).map(|i|json!({
            "id":format!("node/{i}"), "name":format!("Rivière {i}"),
            "search_name":format!("Rivière {i}"), "details":{"brand":"Café"},
            "category":"amenity","type":"cafe","lat":45.5,"lon":-73.5,"geo_lat":45.5,"geo_lon":-73.5
        })).collect();
        let save = |path: &str, rows: &[Value]| {
            std::fs::write(
                file(path),
                rows.iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        };
        save("before", &docs)?;
        docs[3]["name"] = json!("Bistro");
        docs[3]["search_name"] = json!("Bistro");
        save("after", &docs)?;
        let config = json!({"docPageSize":8,"adaptiveDocPages":true,"mixedDocPages":true,"numericDocDeltas":true,"osmDocs":31});
        rf_search::build(&file("before"), &file("base"), &config)?;
        let update = rf_search::update(
            &file("base"),
            &file("before"),
            &file("after"),
            &file("updated"),
            &config,
        )?;
        ensure!(update["generations"].is_array(), "missing test generation");
        for dir in [file("base"), file("updated")] {
            let store = Store::new(Arc::new(InMemory::new()), "test")?;
            store.tree(&dir, "shards/q")?;
            let mut protected = Protected::default();
            search(
                &store,
                &Inventory::default(),
                COMPACT,
                false,
                &mut protected,
            )?;
            let mut packs = 0;
            for entry in walkdir::WalkDir::new(&dir)
                .into_iter()
                .filter_entry(|e| e.file_name() != "_build")
            {
                let entry = entry?;
                let name = entry
                    .path()
                    .strip_prefix(&dir)?
                    .to_string_lossy()
                    .replace('\\', "/");
                if immutable(&name) {
                    let key = format!("shards/q/{name}");
                    ensure!(protected.contains(&key), "unprotected live pack {key}");
                    packs += 1;
                }
            }
            ensure!(packs > 0, "no test packs");
        }
        Ok(())
    }

    #[test]
    fn generations_resolve_lazy_tables_and_reject_cycles() -> Result<()> {
        let store = fixture()?;
        let mut root = compact();
        root["generations"] = json!([{"manifest":"manifest.gen0000.min.json"},{"path":"gen-0001/","manifest":"gen-0001/manifest.min.json"}]);
        put(&store, COMPACT, root.clone())?;
        put(&store, "shards/q/manifest.gen0000.min.json", compact())?;
        store.send("shards/q/manifest.gen0000.json", read(&store, FULL)?)?;
        let mut second = compact();
        second["lazy_manifests"]["full"] = json!("manifest.full.json");
        put(&store, "shards/q/gen-0001/manifest.min.json", second)?;
        store.send("shards/q/gen-0001/manifest.json", read(&store, FULL)?)?;
        put(
            &store,
            "shards/q/gen-0001/manifest.full.json",
            json!({"object_store":{"pack_table":{"docs":["other.bin"]}}}),
        )?;
        let mut protected = Protected::default();
        search(
            &store,
            &Inventory::default(),
            COMPACT,
            false,
            &mut protected,
        )?;
        assert!(protected.contains(&format!("shards/q/docs/{LIVE}")));
        assert!(protected.contains("shards/q/gen-0001/docs/other.bin"));
        put(&store, "shards/q/manifest.gen0000.min.json", root)?;
        assert!(search(
            &store,
            &Inventory::default(),
            COMPACT,
            false,
            &mut protected
        )
        .is_err());
        assert!(generation_path("shards/q", &json!({"path":"../other/"})).is_err());
        Ok(())
    }

    #[test]
    fn protect_transitive_binary_directories_and_unmanaged_objects() -> Result<()> {
        let mut refs = Protected::default();
        refs.visit("shards/q","",&json!({
            "pages":"terms/pages/", "authority":{"hot_prefixes":42,"root":{"file":"authority/lexicon.bin"}}
        }))?;
        for path in [
            "shards/q/terms/pages/node.bin",
            "shards/q/authority/hot/1.bin",
        ] {
            assert!(refs.contains(path));
        }
        assert!(!refs.contains("shards/q/authority/hot-old/1.bin"));
        assert!(!refs.contains("shards/q/gen-0001/authority/hot/1.bin"));
        assert!(managed(ROAD));
        assert!(managed(OLD));
        for path in [
            "routes/car/q/unknown.aaaaaaaaaaaaaaaaaaaaaaaa.bin",
            "routes/car/q/manifest.json",
            "uploads/old.aaaaaaaaaaaaaaaaaaaaaaaa.bin",
            "shards/q/../old.aaaaaaaaaaaaaaaaaaaaaaaa.bin",
            "shards/q/hash.bin",
        ] {
            assert!(!managed(path));
        }
        Ok(())
    }

    #[test]
    fn changed_publication_or_replaced_object_aborts_delete() -> Result<()> {
        let store = fixture()?;
        let inventory = list(&store, "test/")?;
        let publication = Publication::read(&store)?;
        put(&store, ROOT, json!({"format":"changed"}))?;
        let keys = vec![OLD.to_owned()];
        assert!(delete(&store, &publication, &inventory, &keys).is_err());
        store.send(ROOT, publication.root.clone())?;
        store.send(OLD, vec![3, 2, 1])?;
        assert!(delete(&store, &publication, &inventory, &keys).is_err());
        assert_eq!(read(&store, OLD)?, [3, 2, 1]);
        Ok(())
    }

    // Small valid raw PBF. Two nodes, one bidirectional residential way.
    fn road_pbf() -> Vec<u8> {
        fn field(tag: u8, bytes: &[u8]) -> Vec<u8> {
            assert!(bytes.len() < 128);
            [&[tag * 8 + 2, bytes.len() as u8][..], bytes].concat()
        }
        fn blob(kind: &[u8], bytes: &[u8]) -> Vec<u8> {
            let body = field(1, bytes);
            let mut header = field(1, kind);
            header.extend([24, body.len() as u8]);
            let mut out = (header.len() as u32).to_be_bytes().to_vec();
            out.extend(header);
            out.extend(body);
            out
        }
        let strings = [
            field(1, b""),
            field(1, b"highway"),
            field(1, b"residential"),
        ]
        .concat();
        let group = [
            field(1, &[8, 2, 64, 0, 72, 0]),
            field(1, &[8, 4, 64, 0, 72, 100]),
            field(3, &[8, 5, 18, 1, 1, 26, 1, 2, 66, 2, 2, 2]),
        ]
        .concat();
        let block = [field(1, &strings), field(2, &group)].concat();
        [
            blob(b"OSMHeader", &field(4, b"OsmSchema-V0.6")),
            blob(b"OSMData", &block),
        ]
        .concat()
    }

    #[test]
    fn native_road_pack_table_and_longer_grace_protect_every_live_record() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let store = fixture()?;
        let input = tmp.path().join("roads.pbf");
        let out = tmp.path().join("car");
        std::fs::write(&input, road_pbf())?;
        let manifest = rf_roads::build(
            &input,
            &out,
            "car",
            &json!({
                "portalRegions":[{"id":"adjacent","bbox":[-1,-1,1,1]}],
                "timeBuckets":[{"name":"rush","rules":[{"dayMask":31,"startHour":7,"endHour":10}]}],
            }),
        )?;
        assert_eq!(manifest["portalCandidates"], 2);
        let base = "routes/car/q";
        store.tree(&out, base)?;
        let index = json!({"profile":"car","base":format!("{base}/"),"manifest":manifest});
        put(
            &store,
            CATALOG,
            json!({"format":"rangefind-route-catalog-v1","indexes":[index]}),
        )?;
        let state = tmp.path().join("state");
        let report = tmp.path().join("report");
        let now = Utc::now();
        let scan = |days| {
            run_at(
                &store,
                "bucket",
                true,
                (7, 14),
                &state,
                &report,
                now + Duration::days(days),
            )
        };
        let initial = scan(0)?;
        assert_eq!(initial["resolvedRoads"], 1);
        assert_eq!(initial["pendingObjects"], 2);
        assert_eq!(initial["pendingRoadBytes"], 3);
        assert_eq!(scan(7)?["deletedObjects"], 1);
        assert!(store.previous(ROAD)?.bytes.is_some());
        assert_eq!(scan(14)?["deletedObjects"], 1);
        assert!(store.previous(ROAD)?.bytes.is_none());
        for entry in walkdir::WalkDir::new(&out) {
            let file = entry?;
            if file.file_type().is_file() {
                let key = format!("{base}/{}", file.path().strip_prefix(&out)?.display());
                assert_eq!(read(&store, &key)?, std::fs::read(file.path())?);
            }
        }
        let root = manifest["root"].as_str().unwrap();
        store.send(&format!("{base}/{root}"), vec![1, 2, 3])?;
        assert!(scan(15).is_err());
        let mut stale = index;
        stale["manifest"]["root"] = json!("root.111111111111111111111111.bin.gz");
        let (refs, resolved) = road(&store, &stale)?;
        assert!(!resolved);
        assert!(refs.contains(ROAD));
        Ok(())
    }

    #[test]
    fn cache_requires_matching_single_part_etag() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let store = fixture()?;
        let mut inventory = Inventory {
            cache: Some(tmp.path().to_owned()),
            ..Default::default()
        };
        let path = tmp.path().join(COMPACT);
        std::fs::create_dir_all(path.parent().unwrap())?;
        let bytes = serde_json::to_vec(&compact())?;
        std::fs::write(&path, &bytes)?;
        let digest = hex::encode(Md5::digest(&bytes));
        inventory
            .etags
            .insert(COMPACT.to_owned(), format!("\"{digest}-2\""));
        assert_eq!(manifest(&store, &inventory, COMPACT)?, compact());
        assert_eq!(inventory.cache_hits.load(Ordering::Relaxed), 0);
        inventory
            .etags
            .insert(COMPACT.to_owned(), format!("\"{digest}\""));
        assert_eq!(manifest(&store, &inventory, COMPACT)?, compact());
        assert_eq!(inventory.cache_hits.load(Ordering::Relaxed), 1);
        std::fs::write(path, b"stale")?;
        assert_eq!(manifest(&store, &inventory, COMPACT)?, compact());
        assert_eq!(inventory.cache_hits.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[test]
    fn malformed_input_must_not_be_marked_as_an_unavailable_network() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let input = tmp.path().join("input.osm.pbf");
        let output = tmp.path().join("index");
        let build = || rf_roads::build(&input, &output, "car", &Value::Null);
        std::fs::write(&input, b"")?;
        assert!(!build().unwrap_err().is::<rf_roads::NoNetwork>());
        // Replace the highway tag key to simulate an extract without roads.
        let mut pbf = road_pbf();
        let offset = pbf.windows(7).position(|w| w == b"highway").unwrap();
        pbf[offset..offset + 7].copy_from_slice(b"amenity");
        std::fs::write(&input, pbf)?;
        assert!(build().unwrap_err().is::<rf_roads::NoNetwork>());
        assert!(!output.exists());
        Ok(())
    }
}

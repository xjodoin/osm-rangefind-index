//! Validate staged objects without exposing their new manifest to readers.
use super::*;
use flate2::read::GzDecoder;
use rangefind::{
    codec::directory::parse_directory_root,
    engine::Engine,
    rt::Promise,
    transport::{FetchRequest, FetchResponse, Transport},
};
use std::{rc::Rc, sync::Arc};

/// Resolve only native artifact metadata. A place name or URL in an
/// initial result is user data, never an object key.
fn references(
    m: &Value,
    base: &str,
    files: &mut HashSet<String>,
    roots: &mut Vec<(String, String, Value)>,
) -> Result<()> {
    match m {
        Value::Object(map) => {
            if m["format"] == "rfdir-v2" {
                roots.push((
                    format!("{base}{}", m["root"].as_str().context("directory root")?),
                    format!("{base}{}", m["pages"].as_str().context("directory pages")?),
                    m["page_files"].clone(),
                ));
            }
            for (key, v) in map {
                if !matches!(key.as_str(), "initial_results" | "meta" | "pack_table") {
                    references(v, base, files, roots)?;
                }
            }
        }
        Value::Array(rows) => {
            for v in rows {
                references(v, base, files, roots)?;
            }
        }
        Value::String(path)
            if path.contains('/') && (path.ends_with(".bin.gz") || path.ends_with(".bin")) =>
        {
            files.insert(format!("{base}{path}"));
        }
        _ => {}
    }
    Ok(())
}

fn inventory(
    prefix: &str,
    dir: &Path,
    manifest: &str,
    files: &mut HashSet<String>,
    roots: &mut Vec<(String, String, Value)>,
    manifests: &mut Vec<String>,
) -> Result<()> {
    let base = manifest
        .rsplit_once('/')
        .map_or("", |(d, _)| &manifest[..=d.len()]);
    let compact = read(&dir.join(manifest))?;
    let m = read(&dir.join(manifest.replace(".min.json", ".json")))?;
    manifests.extend([digest(&compact), digest(&m)]);
    ensure!(
        m["total"] == compact["total"]
            && m["built_at"] == compact["built_at"]
            && [
                "docs",
                "facets",
                "facet_dictionaries",
                "geo",
                "authority",
                "features"
            ]
            .iter()
            .all(|k| m[*k] == compact[*k]),
        "inconsistent manifest pair"
    );
    if let Some(rows) = m["generations"].as_array() {
        ensure!(
            manifest == "manifest.min.json"
                && !rows.is_empty()
                && m["generations"] == compact["generations"],
            "invalid generation set"
        );
        for (n, row) in rows.iter().enumerate() {
            if n == 0 && shared::pinned(prefix, row)?.is_some() {
                inventory(
                    prefix,
                    dir,
                    "manifest.gen0000.min.json",
                    files,
                    roots,
                    manifests,
                )?;
                continue;
            }
            let path = row["manifest"].as_str().context("generation path")?;
            ensure!(
                !path.starts_with('/')
                    && !path.contains("..")
                    && !path.contains('\\')
                    && path != manifest
                    && path.ends_with(".min.json"),
                "invalid generation path"
            );
            inventory(prefix, dir, path, files, roots, manifests)?;
        }
        return Ok(());
    }
    let table = &m["object_store"]["pack_table"];
    let facets = &m["facet_dictionaries"];
    ensure!(
        facets["directory"]["format"] == "rfdir-v2"
            && facets["fields"] == m["facets"]
            && facets["fields"]["category"]["count"].is_u64()
            && facets["directory"]["pack_table"] == table["facets"],
        "missing or inconsistent facet directory"
    );
    for &(group, folder) in rf_search::PACK_GROUPS {
        if group == "docExtras" && table[group].is_null() && m["docs"]["extras"].is_null() {
            continue;
        }
        let entries = table[group]
            .as_array()
            .context("incomplete search pack table")?;
        for name in entries {
            let name = name.as_str().context("invalid pack name")?;
            files.insert(if group == "docValueSidecars" {
                format!("{base}{name}")
            } else {
                format!("{base}{folder}/{name}")
            });
        }
    }
    references(&m, base, files, roots)
}

/// Read the candidate metadata locally and every payload via the object
/// store. This exercises actual range reads, checksums and the shipped codec.
struct Probe {
    store: Arc<Store>,
    dir: PathBuf,
    prefix: String,
}
impl Probe {
    fn fetch_bytes(&self, r: FetchRequest) -> Result<FetchResponse> {
        let path = r
            .url
            .strip_prefix("probe/")
            .context("unexpected probe URL")?;
        let key = self.store.key(path)?;
        let local = path.strip_prefix(&format!("{}/", self.prefix));
        ensure!(
            local.is_some()
                || (self.prefix == shared::CHILD
                    && path.starts_with(&format!("{}/", shared::OWNER))),
            "unexpected probe shard"
        );
        if let Some(path) = local {
            if path.ends_with(".json") {
                let file = self.dir.join(path);
                return if file.is_file() {
                    Ok(FetchResponse::Ok(vec![fs::read(file)?.into()]))
                } else {
                    Ok(FetchResponse::Missing)
                };
            }
        }
        let mut data = vec![];
        if r.ranges.is_empty() {
            data.push(
                self.store
                    .previous(path)?
                    .bytes
                    .context("missing probe object")?
                    .into(),
            );
        } else {
            for range in r.ranges {
                let bytes = self.store.rt.block_on(
                    self.store
                        .backend
                        .get_range(&key, range.offset..range.offset + range.length),
                )?;
                data.push(bytes.to_vec().into());
            }
        }
        Ok(FetchResponse::Ok(data))
    }
}
impl Transport for Probe {
    fn fetch(&self, r: FetchRequest) -> Promise<FetchResponse> {
        match self.fetch_bytes(r) {
            Ok(v) => Promise::resolved(v),
            Err(e) => Promise::rejected(rangefind::Error::new(format!("{e:#}"))),
        }
    }
}
/// Probe a real autocomplete prefix without assuming the display name is
/// searchable (address-only rows and aliases have different authority keys).
fn autocomplete(dir: &Path, manifest: &Value, engine: &Engine) -> Result<()> {
    let build = dir.join("_build");
    let mut rows = rf_search::sidecar::Rows::open(&build, rf_search::sidecar::name(&build))?;
    // Avoid huge single-digit candidate sets when the sorted sidecar starts
    // with "0". Pick a selective prefix from a bounded sample of actual keys.
    let mut prefix = String::new();
    for _ in 0..512 {
        let Some(row) = rows.advance()? else {
            break;
        };
        let key = row[0]
            .as_str()
            .and_then(rangefind::authority::parse_autocomplete_key)
            .context("invalid regional suggestion key")?;
        let token = key
            .normalized
            .split_whitespace()
            .next()
            .context("empty suggestion prefix")?;
        let mut sample: String = token.chars().take(9).collect();
        if sample.chars().count() > 3 {
            sample.pop();
        }
        // Canadian postal prefixes may otherwise be rewritten by the reader.
        while rangefind::authority::address::normalize_postal_code_prefix_spacing(&sample) != sample
        {
            sample.pop();
        }
        if sample.chars().count() > prefix.chars().count() {
            prefix = sample;
        }
        if prefix.chars().count() >= 4 {
            break;
        }
    }
    if prefix.is_empty() {
        ensure!(
            manifest["authority"]["autocomplete"]["keys"]
                .as_u64()
                .unwrap_or(0)
                == 0,
            "missing regional suggestion keys"
        );
        return Ok(());
    }
    let response = engine
        .call_blocking("suggest", json!({"q":prefix,"size":2}))
        .map_err(|e| anyhow::anyhow!("suggest: {e}"))?;
    ensure!(
        response["suggestions"][0]["text"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "known autocomplete prefix returned no suggestion"
    );
    Ok(())
}

/// Imported civic rows can carry display coordinates without geo postings.
/// Use an indexed OSM anchor, prefer a reverse-geocodable address/locality,
/// and only allow empty reverse results for a POI with a working spatial hit.
fn reverse(engine: &Engine, candidates: &[Value]) -> Result<()> {
    let address = |row: &Value| row["category"] == "address";
    let locality = |row: &Value| {
        row["category"] == "place"
            && matches!(
                row["type"].as_str(),
                Some("city" | "town" | "municipality" | "village" | "hamlet")
            )
    };
    let Some(row) = candidates
        .iter()
        .filter(|row| {
            row["lat"].is_number()
                && row["lon"].is_number()
                && row["type"] != "civic_address"
                && row["type"] != "postal_code"
        })
        .max_by_key(|row| (address(row), locality(row)))
    else {
        return Ok(());
    };
    let at = json!({"lat":row["lat"],"lon":row["lon"],"radiusMeters":20});
    let result = engine
        .call_blocking(
            "osm.reverseGeocode",
            json!({"coordinate":at, "size":1, "radiusMeters":20, "localityRadiusMeters":20}),
        )
        .map_err(|e| anyhow::anyhow!("reverse geocode: {e}"))?;
    let hit = &result["results"][0];
    if !hit.is_null() || address(row) || locality(row) {
        ensure!(
            hit["id"].is_string()
                && hit["reverseGeocodeAccuracy"].is_string()
                && (!address(row) || address(hit)),
            "reverse geocoding failed at indexed coordinates"
        );
    } else {
        let nearby = engine
            .call_blocking(
                "search",
                json!({"q":"", "size":1, "geo":{"near":at,"sort":"distance"}}),
            )
            .map_err(|e| anyhow::anyhow!("nearest lookup: {e}"))?;
        ensure!(
            nearby["results"][0]["id"].is_string()
                && nearby["results"][0]["distanceMeters"]
                    .as_f64()
                    .is_some_and(|d| d <= 20.),
            "spatial lookup failed at indexed coordinates"
        );
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn expect_hit(
    store: &Arc<Store>,
    dir: &Path,
    prefix: &str,
    q: &str,
    id: &str,
) -> Result<()> {
    let transport = Rc::new(Probe {
        store: store.clone(),
        dir: dir.to_owned(),
        prefix: prefix.to_string(),
    });
    let engine = Engine::open_blocking(transport, &format!("probe/{prefix}/"), Default::default())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let hits = engine
        .call_blocking("search", json!({"q":q,"size":1,"exact":true}))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    ensure!(hits["results"][0]["id"] == id, "unexpected first result");
    Ok(())
}
fn query(store: &Arc<Store>, dir: &Path, prefix: &str) -> Result<()> {
    let manifest = read(&dir.join("manifest.min.json"))?;
    let total = manifest["total"]
        .as_u64()
        .filter(|&n| n > 0)
        .context("empty region")?;
    let transport = Rc::new(Probe {
        store: store.clone(),
        dir: dir.to_owned(),
        prefix: prefix.to_string(),
    });
    let engine = Engine::open_blocking(transport, &format!("probe/{prefix}/"), Default::default())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let call = |method, params| {
        engine
            .call_blocking(method, params)
            .map_err(|e| anyhow::anyhow!("{method}: {e}"))
    };
    let categories = call("loadFacetValues", json!({"field":"category"}))?;
    let mut anchors = Vec::new();
    if manifest["generations"].is_null() {
        ensure!(
            categories.as_array().map(|a| a.len() as u64)
                == manifest["facets"]["category"]["count"].as_u64(),
            "incomplete category dictionary"
        );
        let docs = call("hydrateRows", json!({"rows":[[0,1],[total-1,1]]}))?;
        ensure!(
            docs[0]["id"].is_string()
                && docs[1]["id"].is_string()
                && docs[0]["index"] == 0
                && docs[1]["index"] == total - 1,
            "document lookup mismatch"
        );
        if let Some(expected) = manifest["initial_results"][0]["id"].as_str() {
            ensure!(docs[0]["id"] == expected, "first document changed");
        }
        anchors.extend(
            docs.as_array()
                .context("missing documents")?
                .iter()
                .cloned(),
        );
        // Prefer a category different from the unfiltered first hit.
        // Facets take arrays. A bare string is interpreted as characters.
        let category = manifest["initial_results"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["category"].as_str())
            .find(|&c| !c.is_empty() && docs[0]["category"] != c)
            .or_else(|| docs[0]["category"].as_str().filter(|c| !c.is_empty()));
        if let Some(category) = category {
            let results = call(
                "search",
                json!({"q":"","size":1,"filters":{"facets":{"category":[category]}}}),
            )?;
            ensure!(
                results["results"][0]["category"] == category,
                "category filter regression"
            );
            anchors.push(results["results"][0].clone());
        }
    }
    // Use a term from the actual regional lexicon which the analyzer
    // preserves verbatim. Civic-only shards may have no text postings.
    let stream = BufReader::new(flate2::read::MultiGzDecoder::new(File::open(
        dir.join("_build/terms.jsonl.gz"),
    )?));
    // A merged vocabulary includes postings from deleted documents.
    // Only tolerate an empty exact hit when tombstones exist. Transport
    // and decode errors always abort on the first attempt.
    let tombstones = manifest["generations"].as_array().is_some_and(|rows| {
        rows.iter()
            .any(|row| row["tombstones"].as_array().is_some_and(|t| !t.is_empty()))
    });
    let mut misses = 0;
    for row in std::io::BufRead::lines(stream).take(4096) {
        let word: String = serde_json::from_str(&row?)?;
        if !(5..=48).contains(&word.len())
            || !word.chars().all(char::is_alphabetic)
            || rangefind::analysis::default_analyzer().query_terms(&word) != [word.as_str()]
        {
            continue;
        }
        let hits = call("search", json!({"q":word,"size":1,"exact":true}))?;
        if hits["results"][0]["id"].is_string() {
            misses = 0;
            break;
        }
        misses += 1;
        if !tombstones || misses >= 4 {
            break;
        }
    }
    ensure!(
        misses == 0,
        "known regional search terms returned no results"
    );
    let result = call("search", json!({"q":"","size":1}))?;
    ensure!(
        result["results"][0]["id"].is_string(),
        "empty region search"
    );
    autocomplete(dir, &manifest, &engine)?;
    anchors.push(result["results"][0].clone());
    reverse(&engine, &anchors)?;
    Ok(())
}

/// Category probes alone cannot detect damage to later dictionary members.
/// Stream all facet pages and packs, including those inherited from deltas.
fn check_facet(store: &Store, path: &str) -> Result<()> {
    use futures::TryStreamExt;
    let key = store.key(path)?;
    let digest = store.rt.block_on(async {
        let mut body = store.backend.get(&key).await?.into_stream();
        let mut sha = Sha256::new();
        while let Some(bytes) = body.try_next().await? {
            sha.update(&bytes);
        }
        Ok::<_, object_store::Error>(hex::encode(sha.finalize()))
    })?;
    ensure!(
        path.ends_with(&format!(".{}.bin.gz", &digest[..24])),
        "facet checksum mismatch: {path}"
    );
    Ok(())
}

/// A failed listing or read aborts publication. Only a confirmed missing
/// object without a local copy warrants rebuilding from the saved corpus.
pub(super) fn shard(
    store: &Arc<Store>,
    dir: &Path,
    prefix: &str,
    identity: &Value,
) -> Result<bool> {
    inspect(store, dir, prefix, identity, true)
}

pub(crate) fn inspect(
    store: &Arc<Store>,
    dir: &Path,
    prefix: &str,
    identity: &Value,
    repair: bool,
) -> Result<bool> {
    ensure!(
        read(&dir.join("_build/identity.json"))? == *identity,
        "changed search identity"
    );
    let mut files = HashSet::new();
    let mut roots = vec![];
    let mut manifests = vec![];
    inventory(
        prefix,
        dir,
        "manifest.min.json",
        &mut files,
        &mut roots,
        &mut manifests,
    )?;
    let shared = shared::check(store, dir, prefix, repair)?;
    if shared == Some(false) {
        return Ok(false);
    }
    let mut inventory = store.inventory(prefix)?;
    let remote = |file: &str| {
        if shared.is_some() && !file.starts_with("gen-") {
            shared::OWNER
        } else {
            prefix
        }
    };
    if shared.is_some() {
        inventory.retain(|name, _| name.starts_with("gen-"));
        inventory.extend(
            store
                .inventory(shared::OWNER)?
                .into_iter()
                .filter(|(name, _)| !name.starts_with("gen-")),
        );
    }
    // A listing is still mandatory. Bind the proof to the reader revision,
    // every local generation and the complete remote binary inventory.
    // Unversioned stores and explicit audits always exercise the reader.
    let proof_path = dir.join("_build/verified.json");
    let proof = if repair {
        verification_key(prefix, identity, &manifests, &inventory)
    } else {
        None
    };
    if let Some(key) = &proof {
        if read(&proof_path).is_ok_and(|saved| {
            saved["key"] == *key
                && saved["at"].as_i64().is_some_and(|ts| {
                    (0..86400).contains(&chrono::Utc::now().timestamp().saturating_sub(ts))
                })
        }) {
            eprintln!("[{}] reused verified inventory {prefix}", now());
            return Ok(true);
        }
    }
    let repaired = std::cell::Cell::new(false);
    let present = |path: &str| -> Result<bool> {
        let key = format!("{}/{path}", remote(path));
        let object = store.key(&key)?;
        let local = dir.join(path);
        let size = inventory.get(path).map_or(0, |r| r.0);
        if !local.is_file() {
            return Ok(size > 0);
        }
        let expected = local.metadata()?.len();
        ensure!(expected > 0, "empty {key}");
        if expected != size {
            if !repair {
                return Ok(false);
            }
            repaired.set(true);
            store.send(&key, fs::read(local)?)?;
            ensure!(
                store.rt.block_on(store.backend.head(&object))?.size == expected,
                "repair failed: {key}"
            );
        }
        Ok(true)
    };
    for (root, pages, count) in roots {
        if !present(&root)? {
            return Ok(false);
        }
        let bytes = store
            .previous(&format!("{}/{root}", remote(&root)))?
            .bytes
            .context("directory unavailable")?;
        ensure!(
            root.ends_with(&format!(".{}.bin.gz", &hash(&bytes)[..24])),
            "directory checksum mismatch"
        );
        let mut raw = vec![];
        GzDecoder::new(&bytes[..]).read_to_end(&mut raw)?;
        let index = parse_directory_root(&raw).map_err(|e| anyhow::anyhow!("{e}"))?;
        ensure!(count == index.pages.len(), "incorrect page count");
        for page in index.pages {
            files.insert(format!("{pages}{}", page.file));
        }
    }
    for file in &files {
        if !present(file)? {
            eprintln!("missing {}/{file}", remote(file));
            return Ok(false);
        }
        if file.contains("facets/packs/") || file.contains("facets/directory-pages/") {
            check_facet(store, &format!("{}/{file}", remote(file)))?;
        }
    }
    query(store, dir, prefix).with_context(|| format!("probing {prefix}"))?;
    if let Some(key) = proof.filter(|_| !repaired.get()) {
        save(
            &proof_path,
            &json!({"key":key,"at":chrono::Utc::now().timestamp()}),
        )?;
    }
    eprintln!(
        "[{}] verified {prefix}: {} search objects",
        now(),
        files.len()
    );
    Ok(true)
}

// Non-payload keys (canonical manifests and legacy ID maps) change as a
// result of publication itself and are checked separately by the publisher.
fn verification_key(
    prefix: &str,
    identity: &Value,
    manifests: &[String],
    inventory: &std::collections::BTreeMap<String, (u64, Option<String>)>,
) -> Option<String> {
    let mut h = Sha256::new();
    // Invalidate cached checks on a new pinned reader or probe implementation.
    h.update(include_bytes!("../../Cargo.toml"));
    h.update(include_bytes!("verify.rs"));
    h.update(serde_json::to_vec(&("probe-v2", prefix, identity, manifests)).ok()?);
    let mut count = 0;
    for (name, (size, etag)) in inventory {
        if !name.ends_with(".bin") && !name.ends_with(".bin.gz") {
            continue;
        }
        let tag = etag.as_deref().filter(|s| !s.is_empty())?;
        if *size == 0 {
            return None;
        }
        h.update(serde_json::to_vec(&(name, size, tag)).ok()?);
        count += 1;
    }
    (count != 0).then(|| hex::encode(h.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proof_rejects_deletion_equal_length_overwrites_and_missing_tags() {
        let mut entries = std::collections::BTreeMap::from([
            ("facets/a.bin".into(), (7, Some("a".to_owned()))),
            ("docs/b.bin.gz".into(), (9, Some("b".to_owned()))),
        ]);
        let key = |entries: &std::collections::BTreeMap<String, (u64, Option<String>)>,
                   manifest: &str| {
            verification_key("shards/x", &json!("id"), &[manifest.into()], entries)
        };
        let first = key(&entries, "one").unwrap();
        assert_ne!(first, key(&entries, "two").unwrap());
        entries.get_mut("facets/a.bin").unwrap().1 = Some("changed".into());
        assert_ne!(first, key(&entries, "one").unwrap());
        entries.get_mut("facets/a.bin").unwrap().1 = None;
        assert!(key(&entries, "one").is_none());
        entries.remove("facets/a.bin");
        assert_ne!(first, key(&entries, "one").unwrap());
    }
    const PREFIX: &str = "shards/test";
    fn staged(dir: &Path, count: usize) -> Result<Arc<Store>> {
        use flate2::{write::GzEncoder, Compression};
        use std::io::Write;
        let source = dir.with_extension("jsonl.gz");
        let mut out = GzEncoder::new(File::create(&source)?, Compression::fast());
        for i in 0..count {
            let lat = 45.5 + (i / 64) as f64 * 0.0001;
            let lon = -73.5 + (i % 64) as f64 * 0.0001;
            let mut doc =
                json!({"id":format!("node/{i}"), "geo_lat":lat,"lat":lat,"geo_lon":lon,"lon":lon});
            let fields = match i {
                0 => {
                    json!({"category":"place","type":"city","name":"Montréal","search_name":"Montréal","population":1500000})
                }
                1 => {
                    json!({"category":"amenity","type":"cafe","name":"Café Rose","search_name":"Café Rose"})
                }
                _ => {
                    json!({"category":"address","type":"house","house_number":i.to_string(),"address":format!("{i} Rue Barbier"),"street":"Rue Barbier","city":"Montréal"})
                }
            };
            doc.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            writeln!(out, "{doc}")?;
        }
        out.finish()?;
        rf_search::build(
            &source,
            dir,
            &json!({"docPageSize":8,"adaptiveDocPages":true,"mixedDocPages":true,"numericDocDeltas":true,"privateIdMap":true}),
        )?;
        save(&dir.join("_build/identity.json"), &json!("candidate"))?;
        let store = Arc::new(Store::new(
            Arc::new(object_store::memory::InMemory::new()),
            "gate",
        )?);
        store.upload_tree(dir, PREFIX, Tree::SearchPacks)?;
        Ok(store)
    }

    #[test]
    #[ignore = "release benchmark with in-memory object storage"]
    fn benchmark_publication_gate() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("index");
        let store = staged(&dir, 4096)?;
        let id = json!("candidate");
        for cached in [false, true] {
            if cached {
                assert!(shard(&store, &dir, PREFIX, &id)?);
            }
            let mut samples = vec![];
            for _ in 0..31 {
                let start = std::time::Instant::now();
                assert!(inspect(&store, &dir, PREFIX, &id, cached)?);
                samples.push(start.elapsed());
            }
            samples.sort_unstable();
            eprintln!(
                "4096 rows, 31 gates, cached={cached}, p50 {:?}, p95 {:?}",
                samples[15], samples[29]
            );
        }
        Ok(())
    }
    #[test]
    fn equal_size_corruption_fails_before_promotion() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("index");
        let store = staged(&dir, 64)?;
        let key = format!("{PREFIX}/manifest.min.json");
        store.send(&key, b"previous".to_vec())?;
        let identity = json!("candidate");
        assert!(shard(&store, &dir, PREFIX, &identity)?);
        let files = store.inventory(PREFIX)?;
        for pattern in [
            "facets/packs/",
            "authority/lexicon-root.",
            "geo/point-packs/",
        ] {
            let path = files
                .keys()
                .find(|p| p.starts_with(pattern))
                .context("fixture pack")?;
            let object = format!("{PREFIX}/{path}");
            let payload = fs::read(dir.join(path))?;
            let mut bad = payload.clone();
            // Corrupt the LAST member to exercise facets beyond the category filter.
            *bad.last_mut().unwrap() ^= 1;
            store.send(&object, bad)?;
            assert!(
                shard(&store, &dir, PREFIX, &identity).is_err(),
                "{pattern} corruption was accepted"
            );
            assert_eq!(store.previous(&key)?.bytes.unwrap(), b"previous");
            store.send(&object, payload)?;
        }
        assert!(shard(&store, &dir, PREFIX, &identity)?);
        // A matching count and docs table cannot attest a mismatched compact manifest.
        let path = dir.join("manifest.min.json");
        let mut manifest = read(&path)?;
        manifest["facet_dictionaries"]["directory"]["root"] = json!("facets/absent.bin.gz");
        save(&path, &manifest)?;
        assert!(shard(&store, &dir, PREFIX, &identity).is_err());
        Ok(())
    }

    #[test]
    fn merged_search_can_skip_a_tombstoned_term() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let old = tmp.path().join("index");
        let dir = tmp.path().join("delta");
        let store = staged(&old, 64)?;
        let source = old.with_extension("jsonl.gz");
        let mut docs = String::new();
        GzDecoder::new(File::open(&source)?).read_to_string(&mut docs)?;
        let fresh = tmp.path().join("fresh");
        fs::write(&fresh, docs.replacen("Montréal", "Zanzibar", 2))?;
        let m = rf_search::update(
            &old,
            &source,
            &fresh,
            &dir,
            &json!({"docPageSize":8,"adaptiveDocPages":true,"mixedDocPages":true,"numericDocDeltas":true,"privateIdMap":true}),
        )?;
        assert_eq!(m["generations"][0]["tombstones"], json!([0]));
        save(&dir.join("_build/identity.json"), &json!("delta"))?;
        store.upload_tree(&dir, PREFIX, Tree::SearchPacks)?;
        assert!(shard(&store, &dir, PREFIX, &json!("delta"))?);
        Ok(())
    }

    #[test]
    fn poi_only_and_civic_only_regions() -> Result<()> {
        for civic in [true, false] {
            let tmp = tempfile::tempdir()?;
            let dir = tmp.path().join("index");
            let source = tmp.path().join("docs");
            let row = if civic {
                json!({"id":"civic/1","name":"10 Rue Rose","address":"10 Rue Rose","category":"address","type":"civic_address","lat":45.5,"lon":-73.5})
            } else {
                json!({"id":"node/1","name":"Café","search_name":"Café","category":"amenity","type":"cafe","lat":45.5,"lon":-73.5,"geo_lat":45.5,"geo_lon":-73.5})
            };
            fs::write(&source, serde_json::to_vec(&row)?)?;
            rf_search::build(&source, &dir, &json!({}))?;
            save(&dir.join("_build/identity.json"), &json!("candidate"))?;
            let store = Arc::new(Store::new(
                Arc::new(object_store::memory::InMemory::new()),
                "gate",
            )?);
            store.upload_tree(&dir, PREFIX, Tree::SearchPacks)?;
            assert!(shard(&store, &dir, PREFIX, &json!("candidate"))?);
        }
        Ok(())
    }
}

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
            && m["docs"] == compact["docs"],
        "inconsistent manifest pair"
    );
    if let Some(rows) = m["generations"].as_array() {
        ensure!(
            manifest == "manifest.min.json"
                && !rows.is_empty()
                && m["generations"] == compact["generations"],
            "invalid generation set"
        );
        for row in rows {
            let path = row["manifest"].as_str().context("generation path")?;
            ensure!(
                !path.starts_with('/')
                    && !path.contains("..")
                    && !path.contains('\\')
                    && path != manifest
                    && path.ends_with(".min.json"),
                "invalid generation path"
            );
            inventory(dir, path, files, roots, manifests)?;
        }
        return Ok(());
    }
    let table = &m["object_store"]["pack_table"];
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
        let key = self.store.key(&format!("{}/{path}", self.prefix))?;
        if path.ends_with(".json") {
            let file = self.dir.join(path);
            return if file.is_file() {
                Ok(FetchResponse::Ok(vec![fs::read(file)?.into()]))
            } else {
                Ok(FetchResponse::Missing)
            };
        }
        let mut data = vec![];
        if r.ranges.is_empty() {
            data.push(
                self.store
                    .previous(&format!("{}/{path}", self.prefix))?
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
    let engine = Engine::open_blocking(transport, "probe/", Default::default())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let call = |method, params| {
        engine
            .call_blocking(method, params)
            .map_err(|e| anyhow::anyhow!("{method}: {e}"))
    };
    if manifest["generations"].is_null() {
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
        }
    }
    // Use a term from the actual regional lexicon which the analyzer
    // preserves verbatim. Civic-only shards may have no text postings.
    let stream = BufReader::new(flate2::read::MultiGzDecoder::new(File::open(
        dir.join("_build/terms.jsonl.gz"),
    )?));
    for row in std::io::BufRead::lines(stream).take(4096) {
        let word: String = serde_json::from_str(&row?)?;
        if !(5..=48).contains(&word.len())
            || !word.chars().all(char::is_alphabetic)
            || rangefind::analysis::default_analyzer().query_terms(&word) != [word.as_str()]
        {
            continue;
        }
        let hits = call("search", json!({"q":word,"size":1,"exact":true}))?;
        ensure!(
            hits["results"][0]["id"].is_string(),
            "known regional search term returned no results"
        );
        break;
    }
    let result = call("search", json!({"q":"","size":1}))?;
    ensure!(
        result["results"][0]["id"].is_string(),
        "empty region search"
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
        dir,
        "manifest.min.json",
        &mut files,
        &mut roots,
        &mut manifests,
    )?;
    let inventory = store.inventory(prefix)?;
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
        let key = format!("{prefix}/{path}");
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
            .previous(&format!("{prefix}/{root}"))?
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
            eprintln!("missing {prefix}/{file}");
            return Ok(false);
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
}

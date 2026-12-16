//! A UK shard may reuse an immutable Great Britain generation. Resolve
//! exactly one known sibling, never arbitrary manifest-provided paths.
use super::*;

pub(crate) const OWNER: &str = "shards/great-britain";
pub(crate) const CHILD: &str = "shards/united-kingdom";
const RELATIVE: &str = "../great-britain/";

pub(crate) fn pinned(base: &str, row: &Value) -> Result<Option<String>> {
    if row["path"] != RELATIVE {
        return Ok(None);
    }
    let name = row["manifest"]
        .as_str()
        .context("missing shared manifest")?;
    let key = name
        .strip_prefix("manifest.shared.")
        .and_then(|n| n.strip_suffix(".min.json"));
    ensure!(
        base == CHILD
            && key.is_some_and(|h| h.len() == 24 && h.bytes().all(|b| b.is_ascii_hexdigit())),
        "invalid shared generation"
    );
    Ok(Some(format!("{OWNER}/{name}")))
}

fn stem(dir: &Path) -> Result<String> {
    let mut h = Sha256::new();
    for suffix in [".min.json", ".json"] {
        h.update(fs::read(dir.join(format!("manifest.gen0000{suffix}")))?);
    }
    Ok(format!(
        "manifest.shared.{}",
        &hex::encode(h.finalize())[..24]
    ))
}

// Local manifest.gen0000 copies survive pruning. Never rely on the
// owner's current canonical manifest or replace an existing pinned pair.
pub(super) fn check(store: &Store, dir: &Path, prefix: &str, repair: bool) -> Result<Option<bool>> {
    if prefix != CHILD {
        return Ok(None);
    }
    let root = read(&dir.join("manifest.min.json"))?;
    let Some(remote) = pinned(prefix, &root["generations"][0])? else {
        return Ok(None);
    };
    ensure!(
        remote == format!("{OWNER}/{}.min.json", stem(dir)?)
            && root["generations"]
                .as_array()
                .is_some_and(|rows| rows.len() == 2)
            && root["generations"][1]["path"]
                .as_str()
                .is_some_and(|path| path.starts_with("gen-")
                    && root["generations"][1]["manifest"] == format!("{path}manifest.min.json")),
        "inconsistent shared generation"
    );
    for suffix in [".json", ".min.json"] {
        let key = remote.replace(".min.json", suffix);
        let expected = fs::read(dir.join(format!("manifest.gen0000{suffix}")))?;
        let old = store.previous(&key)?;
        if repair && old.bytes.is_none() {
            store.commit(&key, expected.clone(), old)?;
        } else if old.bytes.as_ref() != Some(&expected) {
            return Ok(Some(false));
        }
    }
    Ok(Some(true))
}

impl Workers<'_, '_> {
    pub(super) fn shared_base(
        &self,
        region: &Value,
        stats_key: &str,
    ) -> Result<Option<(PathBuf, PathBuf)>> {
        let Some(store) = &self.store else {
            return Ok(None);
        };
        if id(region) != "united-kingdom"
            || self.args.keep_artifacts
            || region["overrides"].is_object()
        {
            return Ok(None);
        }
        let owner = self.root.join(OWNER);
        let (base, key) = {
            let job = self.lock();
            let Some(r) = job.regions.iter().find(|r| id(r) == "great-britain") else {
                return Ok(None);
            };
            let row = &job.db["regions"]["great-britain"];
            if r["overrides"].is_object()
                || row["cleaned"] != true
                || row["pending"] == true
                || row["docs"].as_u64().unwrap_or(0) == 0
            {
                return Ok(None);
            }
            let (key, published, reused) = self.search_checkpoint(r, stats_key, &owner, row)?;
            if !reused || !(published || row["stagedFingerprint"] == key) {
                return Ok(None);
            }
            (job.base("great-britain"), json!(key))
        };
        let m = read(&owner.join("manifest.min.json"))?;
        if m["generations"].is_array()
            || m["local_id_map"] != true
            || !m["lazy_manifests"]["full"].is_null()
            || !base.is_file()
            || !verify::shard(store, &owner, OWNER, &key)?
        {
            return Ok(None);
        }
        Ok(Some((owner, base)))
    }
}

// The normal exact-ID delta join checks the old corpus digest, hashes
// every changed record and emits tombstones, including for GB-only IDs.
// A failed eligibility/size check produces an independent UK shard.
#[derive(Debug)]
pub(super) struct NoDelta;
impl std::fmt::Display for NoDelta {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no suitable shared delta")
    }
}
impl std::error::Error for NoDelta {}

pub(super) fn build(
    owner: &Path,
    old: &Path,
    fresh: &Path,
    tmp: &Path,
    config: &Value,
) -> Result<Value> {
    let mut config = config.clone();
    config["remoteBase"] = json!(true);
    let mut m = rf_search::try_update(owner, old, fresh, tmp, &config)?
        .filter(|m| m["generations"].is_array())
        .ok_or(NoDelta)?;
    ensure!(
        m["generations"].as_array().unwrap().len() == 2 && m["generations"][0]["path"] == "",
        "unexpected shared generation layout"
    );
    let name = format!("{}.min.json", stem(tmp)?);
    m["generations"][0]["path"] = json!(RELATIVE);
    m["generations"][0]["manifest"] = json!(name);
    // A cached UK root must still resolve its own delta while the
    // replacement is staged. Do not overwrite gen-0001/manifest.json.
    let delta = tmp.join("gen-0001");
    let key = hash(fs::read(delta.join("manifest.min.json"))?);
    let dir = format!("gen-{}", &key[..24]);
    fs::rename(delta, tmp.join(&dir))?;
    m["generations"][1]["path"] = json!(format!("{dir}/"));
    m["generations"][1]["manifest"] = json!(format!("{dir}/manifest.min.json"));
    for suffix in [".json", ".min.json"] {
        save(&tmp.join(format!("manifest{suffix}")), &m)?;
    }
    eprintln!(
        "[{}] UK shares {} base rows, {} exclusions, {} delta rows",
        now(),
        m["generations"][0]["total"],
        m["generations"][0]["tombstones"].as_array().unwrap().len(),
        m["generations"][1]["total"]
    );
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn restricted_to_a_pinned_sibling() -> Result<()> {
        let row =
            json!({"path":RELATIVE,"manifest":"manifest.shared.0123456789abcdef01234567.min.json"});
        assert!(pinned(CHILD, &row)?.is_some());
        assert!(pinned("shards/elsewhere", &row).is_err());
        assert!(pinned(
            CHILD,
            &json!({"path":RELATIVE,"manifest":"../manifest.min.json"})
        )
        .is_err());
        Ok(())
    }

    fn compare(base: &Path, child: &Path, bench: bool) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path();
        let gb = path.join("great-britain");
        let uk = path.join("united-kingdom");
        let standalone = path.join("standalone");
        let config = json!({"docPageSize":8,"adaptiveDocPages":true,"mixedDocPages":true,"numericDocDeltas":true,"privateIdMap":true});
        let store = Arc::new(Store::new(
            Arc::new(object_store::memory::InMemory::new()),
            "dedup",
        )?);
        let start = Instant::now();
        let expected = rf_search::build(child, &standalone, &config)?;
        let independent = start.elapsed();
        store.upload_tree(&standalone, "standalone", Tree::SearchPacks)?;
        rf_search::build(base, &gb, &config)?;
        store.upload_tree(&gb, OWNER, Tree::SearchPacks)?;
        prune_shard(&gb)?;
        let start = Instant::now();
        let m = build(&gb, base, child, &uk, &config)?;
        let shared = start.elapsed();
        assert_eq!(m["total"], expected["total"]);
        assert_eq!(m["generations"][0]["path"], RELATIVE);
        assert!(m["generations"][1]["total"].as_u64().unwrap() > 0);
        save(&uk.join("_build/identity.json"), &json!("uk"))?;
        store.upload_tree(&uk, CHILD, Tree::SearchPacks)?;
        let size = |name: &str| -> Result<u64> {
            Ok(store.inventory(name)?.values().map(|(n, _)| *n).sum())
        };
        let original = size("standalone")?;
        let delta = size(CHILD)?;
        assert!(verify::shard(&store, &uk, CHILD, &json!("uk"))?);
        store.upload_tree(&uk, CHILD, Tree::SearchMetadata)?;
        crate::gc::assert_reachable(&store, CHILD, &[OWNER, CHILD])?;
        prune_shard(&uk)?;
        let mut common = None;
        intersect_facets(&mut common, &uk, &m)?;
        assert!(common.unwrap().contains_key("category"));
        let mut invalid = m.clone();
        invalid["generations"][1]["manifest"] = json!("gen-1/../../manifest.min.json");
        assert!(intersect_facets(&mut None, &uk, &invalid).is_err());
        store.send(&format!("{OWNER}/manifest.min.json"), b"changed".to_vec())?;
        assert!(verify::inspect(&store, &uk, CHILD, &json!("uk"), false)?);
        if !bench {
            verify::expect_hit(&store, &uk, CHILD, "Belfast", "node/999")?;
            assert_eq!(m["generations"][0]["tombstones"], json!([508, 509]));
        }
        if bench {
            eprintln!("UK only: independent {independent:?}, {original} pack bytes; shared {shared:?}, {delta} pack bytes, {} bytes with metadata and pin",size(CHILD)?+fs::metadata(uk.join("manifest.gen0000.min.json"))?.len()+fs::metadata(uk.join("manifest.gen0000.json"))?.len());
            assert!(delta < original);
        }
        let first = read(&uk.join("manifest.gen0000.min.json"))?;
        let key = store.key(&format!(
            "{OWNER}/{}",
            first["docs"]["pages"]["pointers"]["file"].as_str().unwrap()
        ))?;
        store.rt.block_on(store.backend.delete(&key))?;
        assert!(!verify::inspect(&store, &uk, CHILD, &json!("uk"), false)?);
        Ok(())
    }

    #[test]
    fn sharing_survives_owner_replacement_and_detects_missing_objects() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let gb = tmp.path().join("gb");
        let uk = tmp.path().join("uk");
        let mut a = File::create(&gb)?;
        let mut b = File::create(&uk)?;
        for i in 0..512 {
            let mut doc = json!({"id":format!("node/{i}"),"name":"London","search_name":"London","category":"place","type":"city","lat":51.5,"lon":-0.1,"geo_lat":51.5,"geo_lon":-0.1});
            writeln!(a, "{doc}")?;
            if i == 508 {
                continue;
            }
            if i == 509 {
                doc["name"] = json!("New London");
            }
            writeln!(b, "{doc}")?;
        }
        writeln!(
            b,
            "{}",
            json!({"id":"node/999","name":"Belfast","search_name":"Belfast","category":"place","type":"city","lat":54.6,"lon":-5.9,"geo_lat":54.6,"geo_lon":-5.9})
        )?;
        compare(&gb, &uk, false)
    }

    #[test]
    fn late_owner_converts_staged_uk_without_losing_resume_state() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut args = Options::parse_from(["osm-indexer"]);
        args.work = tmp.path().to_owned();
        let regions = vec![
            json!({"id":"great-britain"}),
            json!({"id":"united-kingdom"}),
        ];
        let store = Arc::new(Store::new(
            Arc::new(object_store::memory::InMemory::new()),
            "test",
        )?);
        let mut job = Job {
            args: &args,
            config: json!({}),
            regions: regions.clone(),
            profiles: vec![],
            root: args.work.join("public"),
            work: args.work.join("native-v1"),
            db: json!({"schema":1,"regions":{},"run":{}}),
            store: Some(store.clone()),
            reserve: 0,
            deadline: None,
            last_status: None,
        };
        fs::create_dir_all(&job.work)?;
        let mut inputs = vec![];
        for (i, r) in regions.iter().enumerate() {
            let k = id(r);
            fs::create_dir_all(job.data(k))?;
            let path = job.pending(k);
            let mut data = File::create(&path)?;
            for n in 0..100 + i {
                let name = if n == 100 { "Belfast" } else { "London" };
                writeln!(
                    data,
                    "{}",
                    json!({"id":format!("node/{n}"),"name":name,"search_name":name,"category":"place","type":"city","lat":51.5,"lon":-0.1,"geo_lat":51.5,"geo_lon":-0.1})
                )?;
            }
            job.db["regions"][k] =
                json!({"pending":true,"corpusKey":k,"docs":100+i,"bytes":path.metadata()?.len()});
            inputs.push((k.to_owned(), path));
        }
        let (stats, summary) = job.score(&inputs)?;
        let key = digest(&summary);
        let workers = Workers::new(&mut job);
        let uk = workers.search(&regions[1], &stats, &key, true)?;
        assert!(read(&uk.join("manifest.min.json"))?["generations"].is_null());
        workers.build(&regions[0], &stats, &key)?;
        // Force the optional join to decline. No independent rebuild or swap.
        let before = fs::read(uk.join("manifest.min.json"))?;
        workers.lock().config["maxGenerations"] = json!(1);
        workers.search(&regions[1], &stats, &key, true)?;
        assert_eq!(before, fs::read(uk.join("manifest.min.json"))?);
        workers.lock().config["maxGenerations"] = json!(6);
        workers.build(&regions[1], &stats, &key)?;
        let shared = read(&uk.join("manifest.min.json"))?;
        assert_eq!(shared["generations"][0]["path"], RELATIVE);
        assert_eq!(shared["total"], 101);
        verify::expect_hit(&store, &uk, CHILD, "Belfast", "node/100")?;
        job.db = read(&job.work.join("state.json"))?;
        Workers::new(&mut job).build(&regions[1], &stats, &key)?;
        assert_eq!(read(&uk.join("manifest.min.json"))?, shared);
        Ok(())
    }

    #[test]
    #[ignore = "set RF_OVERLAP_DIR to paired regional JSONL samples"]
    fn benchmark_shared() -> Result<()> {
        let d = PathBuf::from(std::env::var("RF_OVERLAP_DIR")?);
        compare(
            &d.join("great-britain.gz"),
            &d.join("united-kingdom.gz"),
            true,
        )
    }
}

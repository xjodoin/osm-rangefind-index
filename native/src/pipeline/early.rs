//! Stream search packs for completed regions using the same frozen scoring
//! baseline as the live index. Only region descriptors cross the worker boundary.
use super::*;
use crate::store::Previous;
use std::sync::{mpsc, Condvar, Mutex};

type Roots = Option<(Previous, Previous)>;

// Publish a versioned manifest pair first. A failed conditional root write
// leaves the previous shard reachable, including through cached root URLs.
// Cross-region routing tables are only safe to switch as a complete set.
fn publish(
    store: &Store,
    prior: &mut Roots,
    dir: &Path,
    k: &str,
    drift: f64,
) -> Result<Option<u64>> {
    let Some(pair) = prior.as_ref() else {
        return Ok(None);
    };
    let Some(bytes) = pair.1.bytes.as_ref() else {
        return Ok(None);
    };
    let mut root: Value = serde_json::from_slice(bytes)?;
    if !root["text_routing"].is_null()
        || !root["suggest_routing"].is_null()
        || pair
            .0
            .bytes
            .as_deref()
            .map(serde_json::from_slice::<Value>)
            .transpose()?
            .as_ref()
            != Some(&root)
    {
        return Ok(None);
    }
    let compact = fs::read(dir.join("manifest.min.json"))?;
    let m: Value = serde_json::from_slice(&compact)?;
    if !m["generations"].is_null()
        || m["analysis"] != rangefind::analysis::default_analysis_profile()
        || m["meta"]["region"] != k
    {
        return Ok(None);
    }
    let prefix = format!("shards/{k}");
    let stem = format!("manifest.{}", &hash(&compact)[..24]);
    let name = format!("{stem}.min.json");
    let total = root["total"].as_u64().context("root count")?;
    let frozen = root["scoring_stats"]["total"]
        .as_u64()
        .context("missing frozen total")?;
    let entry = root["shards"]
        .as_array_mut()
        .context("root shards")?
        .iter_mut()
        .find(|s| id(s) == k)
        .context("missing shard")?;
    if entry["path"] != format!("{prefix}/") {
        return Ok(None);
    }
    let count = total
        .checked_sub(entry["total"].as_u64().context("old count")?)
        .and_then(|n| n.checked_add(m["total"].as_u64()?))
        .context("invalid shard count")?;
    if frozen.abs_diff(count) as f64 > drift * frozen as f64 {
        return Ok(None);
    }
    if entry["manifest"] == name && entry["total"] != m["total"] {
        return Ok(None);
    }
    if entry["manifest"] != name {
        store.send(
            &format!("{prefix}/{stem}.json"),
            fs::read(dir.join("manifest.json"))?,
        )?;
        store.send(&format!("{prefix}/{name}"), compact.clone())?;
        entry["manifest"] = json!(name);
        entry["total"] = m["total"].clone();
        attach_coverage(entry, &m);
        entry["features"] = json!({});
        for key in ["facetSummaryUint32", "geoCapsules", "geoCategoryCells"] {
            if m["features"][key] == true {
                entry["features"][key] = json!(true);
            }
        }
        root["total"] = json!(count);
        root["built_at"] = json!(now());
        let next = serde_json::to_vec(&root)?;
        store.root(next.clone(), prior.take().unwrap())?;
        let fresh = (
            store.previous("manifest.json")?,
            store.previous("manifest.min.json")?,
        );
        ensure!(
            fresh.0.bytes.as_ref() == Some(&next) && fresh.1.bytes.as_ref() == Some(&next),
            "concurrent root update"
        );
        *prior = Some(fresh);
        eprintln!(
            "[{}] published verified region {k} ({count} global documents)",
            now()
        );
    }
    // Direct regional readers still use the canonical names.
    if store
        .previous(&format!("{prefix}/manifest.min.json"))?
        .bytes
        .as_ref()
        != Some(&compact)
    {
        store.upload_tree(dir, &prefix, Tree::SearchMetadata)?;
    }
    // Require a readable versioned manifest even when replaying a staged
    // checkpoint from a prior process. A failed verification retains both inputs.
    if store.previous(&format!("{prefix}/{name}"))?.bytes.as_ref() != Some(&compact) {
        return Ok(None);
    }
    Ok(m["total"].as_u64())
}

pub(super) struct Baseline {
    path: PathBuf,
    key: String,
}

impl Job<'_> {
    pub(super) fn early_baseline(&self, ids: &[String], root: &Value) -> Result<Option<Baseline>> {
        if self.args.roads_only
            || self.args.partial
            || self.args.force_stats
            || !self.args.regions.is_empty()
            || self.store.is_none()
            || root["format"] != "rangefind-sharded-v1"
            || root["shards"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| s["id"].as_str())
                .ne(ids.iter().map(|s| Some(s.as_str())))
        {
            return Ok(None);
        }
        let Some(total) = root["total"].as_u64() else {
            return Ok(None);
        };
        let Some((path, stats)) = self.frozen(ids, total)? else {
            return Ok(None);
        };
        if !stats["df_terms"].is_u64()
            || ["total", "df_terms"]
                .iter()
                .any(|k| stats[*k] != root["scoring_stats"][*k])
        {
            return Ok(None);
        }
        Ok(Some(Baseline {
            path,
            key: digest(&stats),
        }))
    }
}

// Allow up to `region_workers` concurrent jobs with at most one heavy
// (exclusive) job running alongside light ones while headroom permits.
// Track waiting heavy jobs so light arrivals cannot starve them.
#[derive(Default)]
struct Slots {
    active: usize,
    exclusive: bool,
    heavy_waiting: usize,
}
#[derive(Default)]
pub(super) struct Gate {
    slots: Mutex<Slots>,
    wake: Condvar,
}
struct Permit<'a> {
    gate: &'a Gate,
    heavy: bool,
}
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut slots = self.gate.slots.lock().unwrap();
        slots.active -= 1;
        if self.heavy {
            slots.exclusive = false;
        }
        self.gate.wake.notify_all();
    }
}
impl Gate {
    pub(super) fn run<T>(
        &self,
        group: &Workers,
        light: bool,
        f: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let _permit = self.enter(group, light)?;
        f()
    }
    fn enter(&self, group: &Workers, light: bool) -> Result<Permit<'_>> {
        let workers = group.args.region_workers.max(1) as usize;
        let mut slots = self.slots.lock().unwrap();
        if !light {
            slots.heavy_waiting += 1;
            while slots.active != 0
                && (slots.exclusive || slots.active >= workers || !group.headroom())
            {
                slots = self.wake.wait(slots).unwrap();
            }
            slots.heavy_waiting -= 1;
            slots.active += 1;
            slots.exclusive = true;
        } else {
            while slots.active != 0
                && (slots.active >= workers
                    || !group.headroom()
                    || (!slots.exclusive && slots.heavy_waiting > 0))
            {
                slots = self.wake.wait(slots).unwrap();
            }
            slots.active += 1;
        }
        drop(slots);
        let permit = Permit {
            gate: self,
            heavy: !light,
        };
        self.wake.notify_all();
        group.check()?;
        Ok(permit)
    }
}

impl Workers<'_, '_> {
    fn retire_input(&self, k: &str, published: Option<u64>) -> Result<()> {
        let Some(total) = published else {
            return Ok(());
        };
        if self.args.keep_artifacts && !self.args.prune {
            return Ok(());
        }
        let mut job = self.lock();
        let entry = &job.db["regions"][k];
        if entry["pending"] == true
            && entry["docs"] == total
            && entry["corpusKey"].is_string()
            && entry["builtFingerprint"].is_string()
            && entry["builtFingerprint"] == entry["stagedFingerprint"]
        {
            let bytes = job.base(k).metadata().map_or(0, |f| f.len());
            job.promote(k)?;
            eprintln!(
                "[{}] promoted verified input {k}, previous base {bytes} bytes",
                now()
            );
        }
        Ok(())
    }
    // One serial search consumer owns the roots and each completed shard.
    // A pruned, staged shard needs only inventory and reader checks. It can
    // overlap a large extraction without admitting another builder. Keep
    // recovery, grouping, large legacy ID maps and rebuilds under the gate.
    fn verify_ready(&self, region: &Value, stats_key: &str) -> Result<Option<PathBuf>> {
        let k = id(region);
        let row = self.lock().db["regions"][k].clone();
        if row["cleaned"] != true || !row["stagedFingerprint"].is_string() {
            return Ok(None);
        }
        let prefix = format!("shards/{k}");
        let dir = self.root.join(&prefix);
        if dir.with_extension("previous").try_exists()?
            || dir.with_extension("partial").try_exists()?
        {
            return Ok(None);
        }
        let (identity, published, reused) =
            self.search_checkpoint(region, stats_key, &dir, &row)?;
        if published || !reused || row["stagedFingerprint"] != identity {
            return Ok(None);
        }
        let m = read(&dir.join("manifest.min.json"))?;
        if !m["generations"].is_null()
            || !m["docs"]["pages"].is_object()
            || !m["docs"]["pointers"].is_null()
            || (m["local_id_map"] != true && !parallel::light_shard(&row))
        {
            return Ok(None);
        }
        self.check()?;
        let store = self.store.as_ref().context("missing store")?;
        if !verify::shard(store, &dir, &prefix, &row["builtFingerprint"])? {
            return Ok(None);
        }
        self.check()?;
        // The cleaned flag is durable before pruning begins. Finish any
        // cleanup interrupted by a previous stop after rechecking the packs.
        if !self.args.keep_artifacts || self.args.prune {
            prune_shard(&dir)?;
        }
        Ok(Some(dir))
    }

    pub(super) fn stream_search(
        &self,
        baseline: Option<Baseline>,
        prior: &mut Roots,
        mut ready: Vec<Value>,
        acquire: impl FnOnce(Option<&mpsc::SyncSender<Value>>, &Gate) -> Result<()>,
    ) -> Result<()> {
        let gate = Gate::default();
        let Some(stats) = baseline else {
            return acquire(None, &gate);
        };
        // Drain small completed checkpoints first after upgrading a running
        // job. New arrivals are bounded to avoid building a second backlog.
        ready.sort_by_key(|r| {
            let job = self.lock();
            let row = &job.db["regions"][id(r)];
            (
                !row["stagedFingerprint"].is_string(),
                row["docs"].as_u64().unwrap_or(u64::MAX),
            )
        });
        eprintln!(
            "[{}] streaming regional search with {} ready checkpoints",
            now(),
            ready.len()
        );
        std::thread::scope(|scope| {
            let (tx, rx) = mpsc::sync_channel(2);
            let gate = &gate;
            let worker = scope.spawn(move || -> Result<()> {
                // Keep a build permit until its upload, verification, root CAS
                // and cleanup finish. An exclusive region remains a barrier.
                let prior = Mutex::new(prior);
                overlap::stream(
                    ready.into_iter().chain(rx),
                    |region| {
                        let k = id(&region);
                        self.check()?;
                        let room = self.args.region_workers > 1 && self.headroom();
                        if room {
                            if let Some(dir) = self
                                .verify_ready(&region, &stats.key)
                                .with_context(|| format!("checking staged search for {k}"))?
                            {
                                return Ok(((k.to_owned(), dir, None, None), false));
                            }
                        }
                        let light = parallel::light_shard(&self.lock().db["regions"][k]);
                        let permit = gate.enter(self, light)?;
                        let (dir, identity) = self
                            .prepare_search(&region, &stats.path, &stats.key)
                            .with_context(|| format!("building search for {k}"))?;
                        let background = room && light && self.headroom() && overlap::fits(&dir)?;
                        Ok((
                            (k.to_owned(), dir, Some(identity), Some(permit)),
                            background,
                        ))
                    },
                    |(key, dir, identity, _permit)| {
                        let k = key.as_str();
                        let dir = if let Some(identity) = identity {
                            self.upload_search(k, dir, identity, true)
                                .with_context(|| format!("staging search for {k}"))?
                        } else {
                            dir
                        };
                        let dir = &dir;
                        let mut lock = prior.lock().unwrap();
                        let prior = &mut **lock;
                        let drift = self.lock().config["statsDriftRatio"]
                            .as_f64()
                            .unwrap_or(0.1);
                        let published = publish(
                            self.store.as_ref().context("missing store")?,
                            prior,
                            dir,
                            k,
                            drift,
                        )?;
                        if published.is_some() {
                            let bytes = prior
                                .as_ref()
                                .and_then(|pair| pair.1.bytes.as_deref())
                                .context("missing verified root")?;
                            let live: Value = serde_json::from_slice(bytes)?;
                            let mut job = self.lock();
                            let changed = job.db["rootPublishedAt"] != live["built_at"];
                            status::streamed(&mut job.db, k, &live);
                            if changed {
                                job.last_status = None;
                                if let Err(e) = job.write_status() {
                                    eprintln!("status update after publishing {k} failed: {e:#}");
                                }
                            }
                        }
                        self.retire_input(k, published)?;
                        self.finish(k)
                    },
                )
            });
            let result = acquire(Some(&tx), gate);
            drop(tx);
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("search worker panicked"))??;
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use std::sync::Arc;
    #[test]
    fn gate_overlaps_light_with_one_heavy_and_serializes_second_heavy() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut args = Options::parse_from(["osm-indexer", "--region-workers", "3"]);
        args.work = tmp.path().to_owned();
        let mut job = Job {
            args: &args,
            config: json!({}),
            regions: vec![],
            profiles: vec![],
            root: args.work.join("public"),
            work: args.work.join("native-v1"),
            db: json!({"schema":1,"regions":{},"run":{}}),
            store: None,
            reserve: 0,
            deadline: None,
            last_status: None,
        };
        let group = Workers::new(&mut job);
        let gate = Gate::default();
        if !group.headroom() {
            return Ok(());
        }
        let first_heavy_done = AtomicBool::new(false);
        let (light_tx, light_rx) = mpsc::channel();
        let (entered_tx, entered_rx) = mpsc::channel();
        std::thread::scope(|scope| -> Result<()> {
            let gate = &gate;
            let group = &group;
            let first_heavy_done = &first_heavy_done;
            let h1 = scope.spawn(move || -> Result<()> {
                gate.run(group, false, || {
                    entered_tx.send(()).unwrap();
                    light_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    std::thread::sleep(Duration::from_millis(20));
                    first_heavy_done.store(true, Ordering::SeqCst);
                    Ok(())
                })
            });
            entered_rx.recv_timeout(Duration::from_secs(5))?;
            let h2 = scope.spawn(move || -> Result<()> {
                gate.run(group, false, || {
                    assert!(first_heavy_done.load(Ordering::SeqCst));
                    Ok(())
                })
            });
            // Light job enters while h1 holds the heavy permit.
            gate.run(group, true, || {
                light_tx.send(()).unwrap();
                Ok(())
            })?;
            h1.join().unwrap()?;
            h2.join().unwrap()?;
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn frozen_search_streams_backlog_and_live_regions_then_commits_metadata() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut args = Options::parse_from(["osm-indexer", "--region-workers", "2"]);
        args.work = tmp.path().to_owned();
        let store = Arc::new(Store::new(
            Arc::new(object_store::memory::InMemory::new()),
            "test",
        )?);
        let regions = vec![json!({"id":"a"}), json!({"id":"b"})];
        let ids = vec!["a".to_owned(), "b".to_owned()];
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
        let mut inputs = Vec::new();
        for k in &ids {
            fs::create_dir_all(job.data(k))?;
            let path = job.pending(k);
            let mut w = GzEncoder::new(File::create(&path)?, Compression::fast());
            for i in 0..12 {
                let doc = json!({"id":format!("{k}/{i}"),"name":"Montréal","search_name":"Montreal","aliases":["Montréal QC"],"details":{"level":"1"},"category":if i==0 {"amenity"} else {"place"},"type":"city","geo_lat":45.5,"geo_lon":-73.5,"lat":45.5,"lon":-73.5,"prominence":10,"population":10000});
                writeln!(w, "{doc}")?;
            }
            w.finish()?;
            job.db["regions"][k] =
                json!({"pending":true,"corpusKey":k,"docs":12,"bytes":path.metadata()?.len()});
            inputs.push((k.clone(), path));
            store.send(&format!("shards/{k}/manifest.min.json"), b"live".to_vec())?;
        }
        let (stats, summary) = job.score(&inputs)?;
        let root = json!({"format":"rangefind-sharded-v1","shards":regions,"total":24,
            "scoring_stats":{"total":24,"df_terms":summary["df_terms"]}});
        let mut bad = root.clone();
        bad["scoring_stats"]["df_terms"] = json!(0);
        assert!(job.early_baseline(&ids, &bad)?.is_none());
        bad = root.clone();
        bad["total"] = json!(100);
        assert!(job.early_baseline(&ids, &bad)?.is_none());
        assert!(job
            .early_baseline(&["b".to_string(), "a".to_string()], &root)?
            .is_none());
        let baseline = job.early_baseline(&ids, &root)?;
        assert!(baseline.is_some());
        Workers::new(&mut job).stream_search(
            baseline,
            &mut None,
            vec![regions[0].clone()],
            |tx, _| {
                tx.unwrap().send(regions[1].clone())?;
                Ok(())
            },
        )?;
        // Simulate a restart. Only content-addressed data has been uploaded.
        job.db = read(&job.work.join("state.json"))?;
        for r in &regions {
            let k = id(r);
            let row = &job.db["regions"][k];
            assert!(row["stagedFingerprint"].is_string());
            assert_eq!(row["builtFingerprint"], row["stagedFingerprint"]);
            assert!(row["uploadedFingerprint"].is_null());
            assert!(job.pending(k).is_file() && !job.base(k).exists());
            let prefix = format!("shards/{k}");
            let dir = job.root.join(&prefix);
            assert!(!dir.join("docs/packs").exists());
            let key = format!("{prefix}/manifest.min.json");
            let compact = fs::read(dir.join("manifest.min.json"))?;
            let pointer = serde_json::from_slice::<Value>(&compact)?["docs"]["pages"]["pointers"]
                ["file"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(store
                .previous(&format!("{prefix}/{pointer}"))?
                .bytes
                .is_some());
            assert_eq!(store.previous(&key)?.bytes.unwrap(), b"live");
            // Simulate both upgrade paths. A pruned dense checkpoint
            // migrates only documents. A missing facet must be repaired.
            let identity = row["builtFingerprint"].clone();
            {
                let group = Workers::new(&mut job);
                // A large region holds the only build permit. Verification
                // must still complete and finish an interrupted prune.
                fs::create_dir_all(dir.join("docs/page-packs"))?;
                let gate = Gate::default();
                gate.run(&group, false, || {
                    assert_eq!(group.verify_ready(r, &digest(&summary))?, Some(dir.clone()));
                    assert!(gate.slots.lock().unwrap().exclusive);
                    assert!(!dir.join("docs/page-packs").exists());
                    Ok(())
                })?;
                assert!(group.verify_ready(r, "changed-scoring")?.is_none());
            }
            let full = read(&dir.join("manifest.json"))?;
            let facet = format!(
                "{prefix}/facets/packs/{}",
                full["object_store"]["pack_table"]["facets"][0]
                    .as_str()
                    .unwrap()
            );
            if k == "a" {
                let corpus = job.pending(k);
                stage(&dir, |tmp| {
                    let m = rf_search::build(
                        &corpus,
                        tmp,
                        &json!({"meta":{"region":k},"scoringStats":stats}),
                    )?;
                    save(&tmp.join("_build/identity.json"), &identity)?;
                    store.upload_tree(tmp, &prefix, Tree::SearchPacks)?;
                    prune_shard(tmp)?;
                    Ok(m)
                })?;
                let bad = tempfile::tempdir()?;
                assert!(rf_search::regroup(&dir, &job.pending("b"), bad.path()).is_err());
                assert!(read(&dir.join("manifest.min.json"))?["docs"]["pointers"].is_object());
            } else {
                store
                    .rt
                    .block_on(store.backend.delete(&store.key(&facet)?))?;
                assert!(!verify::inspect(&store, &dir, &prefix, &identity, false)?);
            }
            let group = Workers::new(&mut job);
            // Neither a dense legacy shard nor a deleted facet may bypass the build gate.
            assert!(group.verify_ready(r, &digest(&summary))?.is_none());
            group.search(r, &stats, &digest(&summary), true)?;
            assert_eq!(store.previous(&key)?.bytes.unwrap(), b"live");
            let updated = read(&dir.join("manifest.min.json"))?;
            let new_pointer = updated["docs"]["pages"]["pointers"]["file"]
                .as_str()
                .unwrap();
            if k == "a" {
                // Dense conversion retains the legacy field list and stores details inline.
                assert_ne!(new_pointer, pointer);
                assert!(updated["id_map_format"].is_null());
                assert!(updated["docs"]["extras"].is_null());
            } else {
                assert_eq!(new_pointer, pointer);
                assert_eq!(updated["docs"]["extras"]["total"], 12);
            }
            assert!(store
                .previous(&format!("{prefix}/{new_pointer}"))?
                .bytes
                .is_some());
            assert!(!dir.join("docs/page-packs").exists());
            assert!(store.previous(&facet)?.bytes.is_some());
            let compact = fs::read(dir.join("manifest.min.json"))?;
            let mut root = root.clone();
            root["shards"] = json!([{"id":"a","path":"shards/a/","total":11},{"id":"b","path":"shards/b/","total":13}]);
            for routed in [true, false] {
                root["text_routing"] = if routed {
                    json!({"root":"x"})
                } else {
                    Value::Null
                };
                for key in ["manifest.json", "manifest.min.json"] {
                    store.send(key, serde_json::to_vec(&root)?)?;
                }
                let mut prior = Some((
                    store.previous("manifest.json")?,
                    store.previous("manifest.min.json")?,
                ));
                let published = publish(&store, &mut prior, &dir, k, 0.1)?;
                assert_eq!(published, if routed { None } else { Some(12) });
                group.retire_input(k, published)?;
                assert_eq!(group.lock().pending(k).is_file(), routed);
                assert_eq!(group.lock().base(k).is_file(), !routed);
                if routed {
                    assert_eq!(store.previous(&key)?.bytes.unwrap(), b"live");
                } else {
                    let saved = prior.unwrap();
                    assert_eq!(saved.0.bytes, saved.1.bytes);
                    let live: Value = serde_json::from_slice(&saved.1.bytes.unwrap())?;
                    assert_eq!(live["total"], if k == "a" { 25 } else { 23 });
                    let name = live["shards"][usize::from(k == "b")]["manifest"]
                        .as_str()
                        .unwrap();
                    assert_eq!(
                        store.previous(&format!("{prefix}/{name}"))?.bytes.unwrap(),
                        compact
                    );
                }
            }
            // Simulate crashes on each side of the state.json write.
            #[cfg(unix)]
            {
                let mut job = group.lock();
                fs::hard_link(job.base(k), job.pending(k))?;
                job.db["regions"][k]["pending"] = json!(true);
                job.promote(k)?;
                fs::hard_link(job.base(k), job.pending(k))?;
                job.recover_promotion(k)?;
                assert!(!job.pending(k).exists());
                fs::write(job.pending(k), b"uncommitted")?;
                job.recover_promotion(k)?;
                assert_eq!(fs::read(job.pending(k))?, b"uncommitted");
                fs::remove_file(job.pending(k))?;
            }
            group.build(r, &stats, &digest(&summary))?;
            assert_eq!(store.previous(&key)?.bytes.unwrap(), compact);
            assert!(job.base(k).is_file() && !job.pending(k).exists());
            assert!(job.db["regions"][k]["stagedFingerprint"].is_null());
        }
        Ok(())
    }
}

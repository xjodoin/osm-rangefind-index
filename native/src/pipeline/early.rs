//! Stream search packs for completed regions using the same frozen scoring
//! baseline as the live index. Mutable metadata waits for the full-corpus
//! drift check. Only region descriptors cross the worker boundary.
use super::*;
use std::sync::{mpsc, Condvar, Mutex};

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

// FIFO prevents a waiting large region from being starved by small ones.
// Do not hold the writer lock or a slot while waiting on the ready queue.
#[derive(Default)]
struct Slots {
    next: u64,
    turn: u64,
    active: usize,
    exclusive: bool,
}
#[derive(Default)]
pub(super) struct Gate {
    slots: Mutex<Slots>,
    wake: Condvar,
}
struct Permit<'a>(&'a Gate);
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut slots = self.0.slots.lock().unwrap();
        slots.active -= 1;
        if slots.active == 0 {
            slots.exclusive = false;
        }
        self.0.wake.notify_all();
    }
}
impl Gate {
    pub(super) fn run<T>(
        &self,
        group: &Workers,
        light: bool,
        f: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let mut slots = self.slots.lock().unwrap();
        let ticket = slots.next;
        slots.next += 1;
        while slots.turn != ticket
            || (slots.active != 0
                && (slots.exclusive
                    || !light
                    || slots.active >= group.args.region_workers as usize
                    || !group.headroom()))
        {
            slots = self.wake.wait(slots).unwrap();
        }
        slots.turn += 1;
        slots.active += 1;
        slots.exclusive = !light;
        drop(slots);
        let _permit = Permit(self);
        self.wake.notify_all();
        group.check()?;
        f()
    }
}

impl Workers<'_, '_> {
    pub(super) fn stream_search(
        &self,
        baseline: Option<Baseline>,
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
            self.lock().db["regions"][id(r)]["docs"]
                .as_u64()
                .unwrap_or(u64::MAX)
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
                for region in ready.into_iter().chain(rx) {
                    let k = id(&region);
                    let light = parallel::light_shard(&self.lock().db["regions"][k]);
                    gate.run(self, light, || {
                        self.search(&region, &stats.path, &stats.key, true)
                            .with_context(|| format!("staging search for {k}"))?;
                        self.finish(k)
                    })?;
                }
                Ok(())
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
                let doc = json!({"id":format!("{k}/{i}"),"name":"Montréal","search_name":"Montreal","category":"place","type":"city","geo_lat":45.5,"geo_lon":-73.5,"lat":45.5,"lon":-73.5,"prominence":10,"population":10000});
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
        Workers::new(&mut job).stream_search(baseline, vec![regions[0].clone()], |tx, _| {
            tx.unwrap().send(regions[1].clone())?;
            Ok(())
        })?;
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
            let pointer = serde_json::from_slice::<Value>(&compact)?["docs"]["pointers"]["file"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(store
                .previous(&format!("{prefix}/{pointer}"))?
                .bytes
                .is_some());
            assert_eq!(store.previous(&key)?.bytes.unwrap(), b"live");
            let group = Workers::new(&mut job);
            group.search(r, &stats, &digest(&summary), true)?;
            assert_eq!(store.previous(&key)?.bytes.unwrap(), b"live");
            group.build(r, &stats, &digest(&summary))?;
            assert_eq!(store.previous(&key)?.bytes.unwrap(), compact);
            assert!(job.base(k).is_file() && !job.pending(k).exists());
            assert!(job.db["regions"][k]["stagedFingerprint"].is_null());
        }
        Ok(())
    }
}

//! Bounded read-ahead. Each downloader holds at most one region and
//! hands it to the build scheduler before requesting another.
use super::*;
use std::sync::{mpsc, Mutex};

pub(super) fn stream<T: Send, U: Send>(
    tasks: Vec<T>,
    workers: usize,
    fetch: impl Fn(T, &AtomicBool) -> U + Sync,
    mut consume: impl FnMut(U) -> Result<()>,
) -> Result<()> {
    let workers = workers.min(tasks.len());
    let queue = Mutex::new(tasks.into_iter());
    let cancel = AtomicBool::new(false);
    std::thread::scope(|scope| {
        // A rendezvous channel bounds both the number of downloads and the
        // completed files waiting on a slow road build.
        let (tx, rx) = mpsc::sync_channel(0);
        for _ in 0..workers {
            let (tx, fetch, queue, cancel) = (tx.clone(), &fetch, &queue, &cancel);
            scope.spawn(move || {
                while !cancel.load(Ordering::Relaxed) {
                    let Some(task) = queue.lock().unwrap().next() else {
                        break;
                    };
                    if tx.send(fetch(task, cancel)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        let result = rx.iter().try_for_each(&mut consume);
        cancel.store(true, Ordering::Relaxed);
        drop(rx);
        result
    })
}

#[derive(Default)]
pub(super) struct Budget {
    pending: Mutex<u64>,
    seeds: std::sync::OnceLock<PathBuf>,
}

impl Budget {
    pub(super) fn available(&self, dir: &Path, reserve: u64, extra: u64) -> bool {
        let pending = self.pending.lock().unwrap();
        room(dir, reserve.saturating_add(*pending), extra).is_ok()
    }

    // Keep the full size reserved until the rename. This can overestimate
    // space during a transfer, but two workers cannot claim the same bytes.
    pub(super) fn with_room<T>(
        &self,
        dir: &Path,
        reserve: u64,
        extra: u64,
        run: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        {
            let mut pending = self.pending.lock().unwrap();
            if let Err(e) = room(dir, reserve.saturating_add(*pending), extra) {
                let Some(path) = self.seeds.get() else {
                    return Err(e);
                };
                replication::purge(path)?;
                room(dir, reserve.saturating_add(*pending), extra)?;
            }
            *pending += extra;
        }
        let result = run();
        *self.pending.lock().unwrap() -= extra;
        result
    }
}

pub(super) struct Task {
    seed: Option<replication::Seed>,
    region: Value,
    dir: PathBuf,
    corpus_key: Option<String>,
    address_identity: Value,
    roads_only: bool,
    config: Value,
    graphs: Vec<(String, Value, bool)>,
    upload: bool,
}

pub(super) struct Graph {
    pub profile: String,
    pub identity: String,
    pub published: bool,
    pub build: bool,
}

pub(super) struct Ready {
    pub source: Input,
    pub key: String,
    pub extract: bool,
    pub config: Value,
    pub graphs: Vec<Graph>,
}

impl Task {
    pub(super) fn plan(job: &Job, region: &Value, prepared: &Value) -> Result<Option<Self>> {
        if !job.selected(region) {
            return Ok(None);
        }
        let k = id(region);
        let row = &job.db["regions"][k];
        let key = row["corpusKey"].as_str().filter(|_| {
            job.corpus(k)
                .metadata()
                .is_ok_and(|m| Some(m.len()) == row["bytes"].as_u64())
        });
        let upload = job.store.is_some();
        let mut graphs = Vec::new();
        if region["roadIndexes"] != false {
            for profile in &job.profiles {
                let graph = &row["roadIndexes"][profile];
                let local = job
                    .root
                    .join(format!("routes/{profile}/{k}/manifest.json"))
                    .is_file();
                graphs.push((profile.clone(), graph.clone(), local));
            }
        }
        if job.db["session"]["done"][k] == true
            && (job.args.roads_only || key.is_some())
            && graphs.iter().all(|(_, g, local)| {
                g["unavailable"] == true
                    || (g["builtFingerprint"].is_string()
                        && if upload {
                            g["uploadedFingerprint"] == g["builtFingerprint"]
                        } else {
                            *local
                        })
            })
        {
            return Ok(None);
        }
        let mut config = job.config["roadIndexes"].clone();
        if !graphs.is_empty() {
            config["portalRegions"] = neighbors(region, &job.regions)?;
        }
        Ok(Some(Self {
            seed: replication::Seed::plan(job, k)?,
            region: region.clone(),
            dir: job.args.work.join("regions").join(k),
            corpus_key: key.map(str::to_owned),
            address_identity: prepared["regions"][k]["identity"].clone(),
            roads_only: job.args.roads_only,
            config,
            graphs,
            upload,
        }))
    }

    pub(super) fn id(&self) -> &str {
        id(&self.region)
    }

    fn prepare(self, source: Input) -> Ready {
        let key = digest(&json!([
            "osm12-native-v1",
            source.key,
            self.address_identity
        ]));
        let extract = !self.roads_only && self.corpus_key.as_ref() != Some(&key);
        let graphs = self
            .graphs
            .into_iter()
            .filter_map(|(profile, row, local)| {
                let identity = digest(&json!(["rf-road-v1", source.key, profile, self.config]));
                let built = row["builtFingerprint"] == identity;
                if built && row["unavailable"] == true {
                    return None;
                }
                let published = self.upload && row["uploadedFingerprint"] == identity;
                Some(Graph {
                    profile,
                    identity,
                    published,
                    build: !built || (!published && !local),
                })
            })
            .collect();
        Ready {
            source,
            key,
            extract,
            config: self.config,
            graphs,
        }
    }

    pub(super) fn fetch(
        mut self,
        client: &Client,
        budget: &Budget,
        reserve: u64,
        check: impl Fn() -> Result<()>,
    ) -> (Value, Result<Ready>) {
        let region = self.region.clone();
        let k = id(&region);
        let result = (|| {
            check()?;
            fs::create_dir_all(&self.dir)?;
            let source = retry(|| Input::describe(&region, &self.dir, client), &check)?;
            let seed = self.seed.take();
            let ready = self.prepare(source);
            if ready.extract || ready.graphs.iter().any(|g| g.build) {
                if let Some(seed) = seed.filter(|_| ready.source.url.is_some()) {
                    budget.seeds.get_or_init(|| seed.dir.clone());
                    seed.acquire(&ready.source, client, budget, reserve, &check)?;
                } else {
                    retry(
                        || ready.source.acquire(client, budget, reserve, &check),
                        &check,
                    )?;
                }
            }
            Ok(ready)
        })();
        eprintln!(
            "[{}] acquisition {} {k}",
            now(),
            if result.is_ok() { "ready" } else { "failed" }
        );
        (region, result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes_ready_regions_while_other_downloads_continue() -> Result<()> {
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let (started, next) = mpsc::channel();
        let mut order = vec![];
        stream(
            vec![0, 1, 2, 3],
            2,
            |i, _| {
                if i == 0 {
                    wait.lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                } else if i >= 2 {
                    started.send(i).unwrap();
                }
                i
            },
            |i| {
                if order.is_empty() {
                    assert_eq!(i, 1);
                    // Worker 0 is still downloading. Worker 1 has received
                    // exactly one more task while the consumer indexes 1.
                    assert_eq!(next.recv_timeout(Duration::from_secs(5))?, 2);
                    assert!(next.try_recv().is_err());
                    release.send(())?;
                }
                order.push(i);
                Ok(())
            },
        )?;
        order.sort();
        assert_eq!(order, [0, 1, 2, 3]);
        Ok(())
    }

    #[test]
    fn consumer_error_cancels_and_joins_inflight_downloads() {
        let (start, ready) = mpsc::channel();
        let stopped = AtomicBool::new(false);
        let result = stream(
            vec![1, 2],
            2,
            |i, cancel| {
                if i == 2 {
                    start.send(()).unwrap();
                    let limit = Instant::now() + Duration::from_secs(5);
                    while !cancel.load(Ordering::Relaxed) && Instant::now() < limit {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    stopped.store(cancel.load(Ordering::Relaxed), Ordering::Relaxed);
                }
                i
            },
            |_| {
                ready.recv_timeout(Duration::from_secs(5))?;
                anyhow::bail!("stop")
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "stop");
        assert!(stopped.load(Ordering::Relaxed));
    }

    #[test]
    fn space_is_shared_and_returned_after_error() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let budget = Budget::default();
        let space = fs2::available_space(dir)?;
        let result: Result<()> = budget.with_room(dir, 0, space / 2, || {
            assert!(budget.with_room(dir, 0, space * 3 / 4, || Ok(())).is_err());
            anyhow::bail!("transfer failed")
        });
        assert_eq!(result.unwrap_err().to_string(), "transfer failed");
        assert_eq!(*budget.pending.lock().unwrap(), 0);
        Ok(())
    }

    #[test]
    fn completed_download_is_reused_and_short_response_is_never_installed() -> Result<()> {
        use std::net::TcpListener;
        let server = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/pbf", server.local_addr()?);
        let tmp = tempfile::tempdir()?;
        let mut input = Input {
            path: tmp.path().join("source.osm.pbf"),
            key: "a".into(),
            modified: String::new(),
            url: Some(url),
            size: 4,
        };
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()?;
        let budget = Budget::default();
        std::thread::scope(|scope| -> Result<()> {
            scope.spawn(move || -> Result<()> {
                for body in ["abcd", "ef"] {
                    let (mut stream, _) = server.accept()?;
                    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                    let mut buf = [0; 2048];
                    let _ = stream.read(&mut buf)?;
                    write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}")?;
                }
                Ok(())
            });
            input.acquire(&client, &budget, 0, &running)?;
            input.acquire(&client, &budget, 0, &running)?;
            input.key = "b".into();
            assert!(input.acquire(&client, &budget, 0, &running).is_err());
            assert_eq!(fs::read(&input.path)?, b"abcd");
            assert_eq!(read(&input.path.with_extension("identity"))?, "a");
            assert_eq!(fs::read_dir(tmp.path())?.count(), 2);
            Ok(())
        })
    }
}

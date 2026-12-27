//! At most `workers` concurrent builds, with at most one heavy region or
//! shard overlapping light ones whenever memory/disk headroom allows. Scoring
//! and root publication remain barriers. No additional region queue.
use super::*;
use std::sync::{Mutex, MutexGuard};

const MIB: u64 = 1024 * 1024;
const HEADROOM: u64 = 6144 * MIB;

fn memory_available() -> Option<u64> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    let kb = text
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?;
    let mut available = kb.saturating_mul(1024);
    // Account for the service's own cgroup limit as well as the host.
    if let Ok(group) = fs::read_to_string("/proc/self/cgroup") {
        if let Some(path) = group.lines().find_map(|line| line.strip_prefix("0::/")) {
            let dir = Path::new("/sys/fs/cgroup").join(path);
            let read_number = |file| {
                fs::read_to_string(dir.join(file))
                    .ok()?
                    .trim()
                    .parse::<u64>()
                    .ok()
            };
            // Long runs fill the cgroup with cached PBF pages. Inactive
            // clean file cache can be reclaimed before allocating more RAM.
            let stat = fs::read_to_string(dir.join("memory.stat")).unwrap_or_default();
            let metric = |key: &str| {
                stat.lines()
                    .find_map(|line| line.strip_prefix(key))
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(0)
            };
            let reclaimable = metric("inactive_file ")
                .saturating_sub(metric("file_dirty "))
                .saturating_sub(metric("file_writeback "));
            for limit in ["memory.high", "memory.max"]
                .into_iter()
                .filter_map(read_number)
            {
                available = available
                    .min(limit.saturating_sub(
                        read_number("memory.current")?.saturating_sub(reclaimable),
                    ));
            }
        }
    }
    Some(available)
}

pub(super) fn light_region(bytes: u64, records: u64) -> bool {
    bytes <= 512 * MIB && records <= 8_000_000
}
pub(super) fn light_shard(row: &Value) -> bool {
    row["bytes"].as_u64().is_some_and(|n| n <= 384 * MIB)
        && row["docs"].as_u64().is_some_and(|n| n <= 5_000_000)
}

pub(super) fn schedule<T: Send>(
    workers: u32,
    headroom: impl Fn() -> bool,
    feed: impl FnOnce(&mut dyn FnMut(T, bool) -> Result<()>) -> Result<()>,
    run: impl Fn(T) -> Result<()> + Sync,
) -> Result<()> {
    std::thread::scope(|scope| {
        struct Active<'s> {
            id: usize,
            heavy: bool,
            handle: std::thread::ScopedJoinHandle<'s, Result<()>>,
        }
        struct NotifyOnDrop {
            id: usize,
            tx: std::sync::mpsc::Sender<usize>,
        }
        impl Drop for NotifyOnDrop {
            fn drop(&mut self) {
                let _ = self.tx.send(self.id);
            }
        }
        let (done_tx, done_rx) = std::sync::mpsc::channel::<usize>();
        let mut active: Vec<Active<'_>> = Vec::new();
        let mut next_id = 0usize;
        let join_id = |active: &mut Vec<Active<'_>>, id: usize| -> Result<()> {
            let Some(pos) = active.iter().position(|a| a.id == id) else {
                return Ok(());
            };
            active
                .remove(pos)
                .handle
                .join()
                .map_err(|_| anyhow::anyhow!("region worker panicked"))?
        };
        let drain_ready = |active: &mut Vec<Active<'_>>| -> Result<()> {
            let mut first_err: Option<anyhow::Error> = None;
            while let Ok(id) = done_rx.try_recv() {
                if let Err(e) = join_id(active, id) {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
            match first_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        };
        let wait_one = |active: &mut Vec<Active<'_>>| -> Result<()> {
            let id = done_rx
                .recv()
                .map_err(|_| anyhow::anyhow!("region completion channel closed"))?;
            join_id(active, id)
        };
        let run = &run;
        let result = feed(&mut |item, light| {
            drain_ready(&mut active)?;
            if workers <= 1 {
                return run(item);
            }
            let heavy = !light;
            while !active.is_empty()
                && ((heavy && active.iter().any(|a| a.heavy))
                    || active.len() >= workers as usize
                    || !headroom())
            {
                wait_one(&mut active)?;
                drain_ready(&mut active)?;
            }
            if active.is_empty() && !headroom() {
                run(item)
            } else {
                let id = next_id;
                next_id += 1;
                let tx = done_tx.clone();
                let handle = scope.spawn(move || {
                    let _notify = NotifyOnDrop { id, tx };
                    run(item)
                });
                active.push(Active { id, heavy, handle });
                Ok(())
            }
        });
        drop(done_tx);
        // Never let another worker touch this job after leaving the stage,
        // including when the foreground fails or the deadline is reached.
        let mut first_err = result.err();
        for entry in active {
            if let Err(e) = entry
                .handle
                .join()
                .map_err(|_| anyhow::anyhow!("region worker panicked"))
                .and_then(|r| r)
            {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    })
}

pub(super) struct Workers<'a, 'b> {
    job: Mutex<&'a mut Job<'b>>,
    pub args: &'b Options,
    pub root: PathBuf,
    pub store: Option<std::sync::Arc<Store>>,
    pub reserve: u64,
    pub deadline: Option<Instant>,
    pub budget: Budget,
}

impl<'a, 'b> Workers<'a, 'b> {
    pub(super) fn new(job: &'a mut Job<'b>) -> Self {
        Self {
            args: job.args,
            root: job.root.clone(),
            store: job.store.clone(),
            reserve: job.reserve,
            deadline: job.deadline,
            budget: Budget::default(),
            job: Mutex::new(job),
        }
    }
    pub(super) fn lock(&self) -> MutexGuard<'_, &'a mut Job<'b>> {
        self.job.lock().expect("checkpoint writer panicked")
    }
    pub(super) fn headroom(&self) -> bool {
        self.budget
            .available(&self.args.work, self.reserve, HEADROOM)
            && memory_available().is_some_and(|n| n >= HEADROOM)
    }
    pub(super) fn progress(&self, phase: &str, current: &str) -> Result<()> {
        let k = current.split('/').next().unwrap();
        let mut job = self.lock();
        job.db["run"]["activeRegions"][k] = json!(phase);
        job.progress(phase, current)
    }
    pub(super) fn finish(&self, k: &str) -> Result<()> {
        let mut job = self.lock();
        if let Some(active) = job.db["run"]["activeRegions"].as_object_mut() {
            active.remove(k);
        }
        job.checkpoint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicUsize, mpsc};

    #[test]
    fn light_and_heavy_overlap_while_two_heavy_regions_serialize() -> Result<()> {
        let barrier = std::sync::Barrier::new(3);
        let first_heavy_done = AtomicBool::new(false);
        let seen = AtomicUsize::new(0);
        schedule(
            4,
            || true,
            |submit| {
                submit(1, false)?;
                submit(2, true)?;
                submit(3, true)?;
                submit(4, false)
            },
            |i| {
                match i {
                    1 => {
                        barrier.wait();
                        std::thread::sleep(Duration::from_millis(20));
                        first_heavy_done.store(true, Ordering::SeqCst);
                    }
                    2 | 3 => {
                        barrier.wait();
                    }
                    4 => assert!(first_heavy_done.load(Ordering::SeqCst)),
                    _ => unreachable!(),
                }
                seen.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )?;
        assert_eq!(seen.load(Ordering::SeqCst), 4);
        Ok(())
    }

    #[test]
    fn finished_light_worker_frees_slot_while_heavy_still_runs() -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let rx = Mutex::new(rx);
        let seen = AtomicUsize::new(0);
        schedule(
            2,
            || true,
            |submit| {
                submit(1, false)?;
                submit(2, true)?;
                submit(3, true)
            },
            |i| {
                match i {
                    1 => rx.lock().unwrap().recv_timeout(Duration::from_secs(5))?,
                    2 => {}
                    3 => tx.send(())?,
                    _ => unreachable!(),
                }
                seen.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )?;
        assert_eq!(seen.load(Ordering::SeqCst), 3);
        Ok(())
    }

    #[test]
    fn limited_headroom_or_one_worker_serializes_all_builds() -> Result<()> {
        for (limit, room) in [(1, true), (2, false)] {
            let count = AtomicUsize::new(0);
            schedule(
                limit,
                || room,
                |submit| {
                    for i in 0..6 {
                        submit(i, true)?;
                    }
                    Ok(())
                },
                |i| {
                    assert_eq!(count.load(Ordering::SeqCst), i);
                    std::thread::sleep(Duration::from_millis(5));
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )?;
            assert_eq!(count.load(Ordering::SeqCst), 6);
        }
        Ok(())
    }

    #[test]
    fn failures_stop_admission_and_wait_for_other_writer() {
        let finished = AtomicBool::new(false);
        let result = schedule(
            2,
            || true,
            |submit| {
                submit(1, true)?;
                submit(2, true)?;
                submit(3, false)
            },
            |i| match i {
                1 => {
                    std::thread::sleep(Duration::from_millis(40));
                    finished.store(true, Ordering::SeqCst);
                    Ok(())
                }
                2 => anyhow::bail!("upload failed"),
                _ => panic!("unexpected admission"),
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "upload failed");
        assert!(finished.load(Ordering::SeqCst));
        assert!(schedule(
            2,
            || true,
            |submit| submit(1, true),
            |_| anyhow::bail!("background error")
        )
        .is_err());
    }

    #[test]
    fn four_light_regions_overlap_before_exclusive_barrier() -> Result<()> {
        let barrier = std::sync::Barrier::new(4);
        let seen = AtomicUsize::new(0);
        schedule(
            4,
            || true,
            |submit| {
                for i in 1..=4 {
                    submit(i, true)?;
                }
                submit(5, false)
            },
            |i| {
                if i <= 4 {
                    barrier.wait();
                } else {
                    assert_eq!(seen.load(Ordering::SeqCst), 4);
                }
                seen.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )?;
        assert_eq!(seen.load(Ordering::SeqCst), 5);
        Ok(())
    }

    #[test]
    fn large_or_unknown_workloads_are_exclusive() {
        assert!(light_region(512 * MIB, 8_000_000));
        assert!(!light_region(512 * MIB + 1, 0));
        assert!(!light_region(MIB, 8_000_001));
        assert!(light_shard(&json!({"bytes":384*MIB,"docs":5_000_000})));
        assert!(!light_shard(&json!({"bytes":385*MIB,"docs":1})));
        assert!(!light_shard(&json!({"bytes":MIB,"docs":5_000_001})));
        assert!(!light_shard(&json!({})));
        assert!(Options::try_parse_from(["osm-indexer", "--region-workers", "9"]).is_err());
    }
}

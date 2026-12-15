//! Exactly one in-flight upload. The caller can prepare one more shard,
//! but cannot publish it, allocate a third slot or return until we join.
use super::*;
const CAP: u64 = 512 * 1024 * 1024;

pub(super) fn fits(dir: &Path) -> Result<bool> {
    let mut size = 0u64;
    for entry in walkdir::WalkDir::new(dir) {
        let entry = entry?;
        if entry.file_type().is_file() {
            size = size.saturating_add(entry.metadata()?.len());
            if size > CAP {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

pub(super) fn stream<I, T: Send>(
    input: impl IntoIterator<Item = I>,
    mut prepare: impl FnMut(I) -> Result<(T, bool)>,
    publish: impl Fn(T) -> Result<()> + Sync,
) -> Result<()> {
    std::thread::scope(|scope| {
        let mut active = None;
        let join = |worker: std::thread::ScopedJoinHandle<'_, Result<()>>| {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("upload worker panicked"))?
        };
        let publish = &publish;
        for item in input {
            let next = prepare(item);
            if let Some(worker) = active.take() {
                join(worker)?;
            }
            let (item, background) = next?;
            if background {
                active = Some(scope.spawn(move || publish(item)));
            } else {
                publish(item)?;
            }
        }
        if let Some(worker) = active {
            join(worker)?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{mpsc, Mutex};

    #[test]
    fn one_build_ahead_and_no_commit_after_failure() -> Result<()> {
        let (tx, rx) = mpsc::sync_channel(0);
        let rx = Mutex::new(rx);
        let mut built = vec![];
        let result = stream(
            0..5,
            |i| {
                built.push(i);
                if i == 1 {
                    tx.send(())?;
                }
                Ok((i, true))
            },
            |i| {
                assert_eq!(i, 0);
                rx.lock().unwrap().recv_timeout(Duration::from_secs(2))?;
                anyhow::bail!("verification failed")
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "verification failed");
        assert_eq!(built, [0, 1]);
        Ok(())
    }

    #[test]
    fn cap_includes_all_packs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        File::create(dir.path().join("large"))?.set_len(CAP)?;
        assert!(fits(dir.path())?);
        fs::write(dir.path().join("extra"), [1])?;
        assert!(!fits(dir.path())?);
        Ok(())
    }

    #[test]
    #[ignore = "release benchmark using real builds and simulated object-store latency"]
    fn benchmark_overlap() -> Result<()> {
        use object_store::{
            memory::InMemory,
            throttle::{ThrottleConfig, ThrottledStore},
        };
        use std::sync::Arc;
        let tmp = tempfile::tempdir()?;
        let input = tmp.path().join("corpus");
        let mut f = std::io::BufWriter::new(File::create(&input)?);
        for i in 0..4096 {
            let lat = 45.5 + i as f64 * 0.00001;
            let doc = json!({"id":format!("node/{i}"),"name":format!("Montreal {i}"),"search_name":format!("Montreal {i}"),"type":"city","category":"place","lat":lat,"geo_lat":lat,"lon":-73.5,"geo_lon":-73.5});
            writeln!(f, "{doc}")?;
        }
        f.flush()?;
        let config = json!({"docPageSize":8,"adaptiveDocPages":true,"mixedDocPages":true,"numericDocDeltas":true,"privateIdMap":true});
        for background in [false, true] {
            let delay = Duration::from_millis(2);
            let backend = ThrottledStore::new(
                InMemory::new(),
                ThrottleConfig {
                    wait_put_per_call: delay,
                    wait_get_per_call: delay,
                    wait_list_per_call: delay,
                    ..Default::default()
                },
            );
            let store = Arc::new(Store::new(Arc::new(backend), "bench")?);
            let start = Instant::now();
            let order = Mutex::new(vec![]);
            stream(
                0..8,
                |i| {
                    let dir = tempfile::tempdir_in(tmp.path())?;
                    let m = rf_search::build(&input, dir.path(), &config)?;
                    assert_eq!(m["total"], 4096);
                    save(&dir.path().join("_build/identity.json"), &json!(i))?;
                    let parallel = background && fits(dir.path())?;
                    Ok(((i, dir), parallel))
                },
                |(i, dir)| {
                    let prefix = format!("shards/s{i}");
                    store.upload_tree(dir.path(), &prefix, Tree::SearchPacks)?;
                    assert!(verify::shard(&store, dir.path(), &prefix, &json!(i))?);
                    store.upload_tree(dir.path(), &prefix, Tree::SearchMetadata)?;
                    prune_shard(dir.path())?;
                    order.lock().unwrap().push(i);
                    Ok(())
                },
            )?;
            assert_eq!(order.into_inner().unwrap(), (0..8).collect::<Vec<_>>());
            eprintln!("8 shards, background={background}: {:?}", start.elapsed());
        }
        Ok(())
    }
}

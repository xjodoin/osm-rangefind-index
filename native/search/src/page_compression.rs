//! Bounded parallel page compression. Batches are assigned round-robin and
//! consumed in input order, keeping pack offsets and hashes reproducible.
//! Each worker has at most one running batch and one queued batch.
use crate::binary::compressed;
use anyhow::{Context, Result};
use std::{
    collections::VecDeque,
    sync::mpsc::{self, Receiver, Sender, SyncSender},
    thread::{self, JoinHandle},
};

type Job = (Vec<Vec<u8>>, Sender<Batch>);
pub type Batch = Vec<(usize, Vec<u8>)>;
const BATCH_BYTES: usize = 256 * 1024;
const BATCH_PAGES: usize = 128;

pub struct Pool {
    workers: Vec<SyncSender<Job>>,
    threads: Vec<JoinHandle<()>>,
    next: usize,
    pending: Vec<Vec<u8>>,
    size: usize,
    results: VecDeque<Receiver<Batch>>,
}
impl Pool {
    pub fn new(workers: usize) -> Result<Self> {
        let mut pool = Self {
            workers: vec![],
            threads: vec![],
            next: 0,
            pending: vec![],
            size: 0,
            results: VecDeque::new(),
        };
        for _ in 0..workers.clamp(1, 8) {
            let (tx, rx) = mpsc::sync_channel::<Job>(1);
            let thread = thread::Builder::new()
                .name("rf-docpage".into())
                .spawn(move || {
                    while let Ok((pages, reply)) = rx.recv() {
                        let batch = pages
                            .into_iter()
                            .map(|page| (page.len(), compressed(&page)))
                            .collect();
                        if reply.send(batch).is_err() {
                            break;
                        }
                    }
                })?;
            pool.threads.push(thread);
            pool.workers.push(tx);
        }
        Ok(pool)
    }
    pub fn push(&mut self, page: Vec<u8>) -> Result<Option<Batch>> {
        self.size += page.len();
        self.pending.push(page);
        if self.pending.len() >= BATCH_PAGES || self.size >= BATCH_BYTES {
            self.dispatch()?;
            if self.results.len() >= 2 * self.workers.len() {
                return self.take();
            }
        }
        Ok(None)
    }
    fn dispatch(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel();
        self.workers[self.next]
            .send((std::mem::take(&mut self.pending), tx))
            .map_err(|_| anyhow::anyhow!("page compressor stopped"))?;
        self.next = (self.next + 1) % self.workers.len();
        self.size = 0;
        self.results.push_back(rx);
        Ok(())
    }
    fn take(&mut self) -> Result<Option<Batch>> {
        self.results
            .pop_front()
            .map(|reply| reply.recv().context("page compressor stopped"))
            .transpose()
    }
    pub fn drain(&mut self) -> Result<Option<Batch>> {
        self.dispatch()?;
        self.take()
    }
}
impl Drop for Pool {
    fn drop(&mut self) {
        self.workers.clear();
        self.results.clear();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

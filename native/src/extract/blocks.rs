//! Keep only the offsets and contents relevant to later passes. Do not rely
//! on Geofabrik's usual sorting or assume one element type per PBF block.
use anyhow::{ensure, Context, Result};
use osmpbf::{Blob, BlobDecode, BlobReader, ByteOffset, PrimitiveBlock};
use rayon::prelude::*;
use std::{collections::BTreeSet, fs::File, io::BufReader, path::Path};

// About 10 MiB, even for pathological PBFs containing many tiny blobs.
// If this fills, subsequent passes simply scan the entire file.
pub(super) const MAX_ENTRIES: usize = 1 << 18;
const DECODE_BATCH: usize = 32;

#[derive(Default)]
pub(super) struct Contents {
    pub nodes: bool,
    pub documents: bool,
    way_bounds: Option<(i64, i64)>,
}

impl Contents {
    pub fn way(&mut self, id: i64) {
        let (low, high) = self.way_bounds.get_or_insert((id, id));
        *low = (*low).min(id);
        *high = (*high).max(id);
    }

    pub fn boundary(&self, ids: &BTreeSet<i64>) -> bool {
        self.way_bounds
            .is_some_and(|(lo, hi)| ids.range(lo..=hi).next().is_some())
    }
}

struct Entry {
    offset: ByteOffset,
    contents: Contents,
}

pub(super) struct Blocks {
    reader: BlobReader<BufReader<File>>,
    entries: Option<Vec<Entry>>,
    limit: usize,
}

impl Blocks {
    // Hold the same file descriptor for all passes. A concurrent rename
    // cannot make an offset refer to an unrelated replacement file.
    pub fn open(path: &Path, limit: usize) -> Result<Self> {
        Ok(Self {
            reader: BlobReader::from_path(path)?,
            entries: Some(Vec::new()),
            limit,
        })
    }

    pub fn scan(
        &mut self,
        discover: bool,
        keep: impl Fn(&Contents) -> bool,
        mut visit: impl FnMut(&PrimitiveBlock, &mut Contents) -> Result<()>,
    ) -> Result<()> {
        let reader = &mut self.reader;
        if let (false, Some(entries)) = (discover, &mut self.entries) {
            let mut seek = true;
            let mut batch: Vec<(usize, Blob)> = Vec::with_capacity(DECODE_BATCH);
            let flush = |batch: &mut Vec<(usize, Blob)>,
                         entries: &mut [Entry],
                         visit: &mut dyn FnMut(&PrimitiveBlock, &mut Contents) -> Result<()>|
             -> Result<()> {
                if batch.is_empty() {
                    return Ok(());
                }
                let decoded: Vec<Result<(usize, PrimitiveBlock)>> = std::mem::take(batch)
                    .into_par_iter()
                    .map(|(idx, blob)| match blob.decode()? {
                        BlobDecode::OsmData(block) => Ok((idx, block)),
                        _ => anyhow::bail!("indexed PBF block changed type"),
                    })
                    .collect();
                for item in decoded {
                    let (idx, block) = item?;
                    visit(&block, &mut entries[idx].contents)?;
                }
                Ok(())
            };
            for idx in 0..entries.len() {
                crate::running()?;
                if !keep(&entries[idx].contents) {
                    seek = true;
                    continue;
                }
                let expected = entries[idx].offset;
                if seek {
                    reader.seek(expected)?;
                }
                let blob = reader.next().context("missing indexed PBF block")??;
                ensure!(blob.offset() == Some(expected), "PBF layout changed");
                batch.push((idx, blob));
                seek = false;
                if batch.len() == DECODE_BATCH {
                    flush(&mut batch, entries, &mut visit)?;
                }
            }
            flush(&mut batch, entries, &mut visit)?;
            return Ok(());
        }

        if !discover {
            reader.seek(ByteOffset(0))?;
        }
        let mut batch: Vec<Blob> = Vec::with_capacity(DECODE_BATCH);
        let flush = |batch: &mut Vec<Blob>,
                     entries: &mut Option<Vec<Entry>>,
                     limit: usize,
                     visit: &mut dyn FnMut(&PrimitiveBlock, &mut Contents) -> Result<()>|
         -> Result<()> {
            if batch.is_empty() {
                return Ok(());
            }
            let decoded: Vec<Result<(Option<ByteOffset>, Option<PrimitiveBlock>)>> =
                std::mem::take(batch)
                    .into_par_iter()
                    .map(|blob| {
                        let offset = blob.offset();
                        let block = match blob.decode()? {
                            BlobDecode::OsmData(block) => Some(block),
                            _ => None,
                        };
                        Ok((offset, block))
                    })
                    .collect();
            for item in decoded {
                let (offset, block) = item?;
                let mut contents = Contents::default();
                if let Some(block) = block {
                    visit(&block, &mut contents)?;
                }
                // Retain a placeholder for headers and unknown types as well,
                // so the next selected entry always starts at a known offset.
                if let Some(list) = entries.as_mut() {
                    if list.len() == limit {
                        *entries = None;
                    } else {
                        list.push(Entry {
                            offset: offset.context("PBF offset unavailable")?,
                            contents,
                        });
                    }
                }
            }
            Ok(())
        };
        for blob in reader {
            crate::running()?;
            batch.push(blob?);
            if batch.len() == DECODE_BATCH {
                flush(&mut batch, &mut self.entries, self.limit, &mut visit)?;
            }
        }
        flush(&mut batch, &mut self.entries, self.limit, &mut visit)?;
        Ok(())
    }
}

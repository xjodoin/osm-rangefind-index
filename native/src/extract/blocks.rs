//! Keep only the offsets and contents relevant to later passes. Do not rely
//! on Geofabrik's usual sorting or assume one element type per PBF block.
use anyhow::{ensure, Context, Result};
use osmpbf::{BlobDecode, BlobReader, ByteOffset, PrimitiveBlock};
use std::{collections::BTreeSet, fs::File, io::BufReader, path::Path};

// About 10 MiB, even for pathological PBFs containing many tiny blobs.
// If this fills, subsequent passes simply scan the entire file.
pub(super) const MAX_ENTRIES: usize = 1 << 18;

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
            for entry in entries {
                crate::running()?;
                if !keep(&entry.contents) {
                    seek = true;
                    continue;
                }
                if seek {
                    reader.seek(entry.offset)?;
                }
                let blob = reader.next().context("missing indexed PBF block")??;
                ensure!(blob.offset() == Some(entry.offset), "PBF layout changed");
                let BlobDecode::OsmData(block) = blob.decode()? else {
                    anyhow::bail!("indexed PBF block changed type")
                };
                visit(&block, &mut entry.contents)?;
                seek = false;
            }
            return Ok(());
        }

        if !discover {
            reader.seek(ByteOffset(0))?;
        }
        for blob in reader {
            crate::running()?;
            let blob = blob?;
            let mut contents = Contents::default();
            if let BlobDecode::OsmData(block) = blob.decode()? {
                visit(&block, &mut contents)?;
            }
            // Retain a placeholder for headers and unknown types as well,
            // so the next selected entry always starts at a known offset.
            if let Some(entries) = &mut self.entries {
                if entries.len() == self.limit {
                    self.entries = None;
                } else {
                    entries.push(Entry {
                        offset: blob.offset().context("PBF offset unavailable")?,
                        contents,
                    });
                }
            }
        }
        Ok(())
    }
}

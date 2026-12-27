//! A bounded external merge for postings, authority keys and global document
//! frequencies. Keys compare as UTF-16, including supplementary characters.
//! Truncated or malformed runs abort the build before publication.
use anyhow::{ensure, Result};
use lz4_flex::frame::{FrameDecoder, FrameEncoder};
use rayon::prelude::*;
use std::{
    cmp::{Ordering, Reverse},
    collections::BinaryHeap,
    fs::{self, File},
    io::{BufReader, BufWriter, Read, Write},
    path::PathBuf,
};

#[derive(Eq, PartialEq)]
pub(crate) struct Row {
    key: String,
    doc: u32,
    score: u32,
}
impl Ord for Row {
    fn cmp(&self, o: &Self) -> Ordering {
        // UTF-8 lexicographic order differs from UTF-16 only for BMP
        // characters above the surrogate range vs supplementary characters.
        let cmp = if self.key.is_ascii() || o.key.is_ascii() {
            self.key.cmp(&o.key)
        } else {
            self.key.encode_utf16().cmp(o.key.encode_utf16())
        };
        cmp.then(self.doc.cmp(&o.doc))
            .then(self.score.cmp(&o.score))
    }
}
impl PartialOrd for Row {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
/// A sorted run has a self-delimiting record format and an explicit end
/// marker. Missing markers signal truncation, even on a record boundary.
pub(crate) trait Record: Ord + Sized {
    const END: &'static [u8];
    fn write(&self, out: &mut impl Write) -> Result<()>;
    fn read(input: &mut impl Read) -> Result<Option<Self>>;
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
    }
}
impl Record for Row {
    const END: &'static [u8] = &[0; 4];
    fn bytes(&self) -> usize {
        self.key.capacity() + 48
    }
    fn write(&self, out: &mut impl Write) -> Result<()> {
        out.write_all(&u32::try_from(self.key.len())?.to_le_bytes())?;
        out.write_all(self.key.as_bytes())?;
        out.write_all(&self.doc.to_le_bytes())?;
        out.write_all(&self.score.to_le_bytes())?;
        Ok(())
    }
    fn read(input: &mut impl Read) -> Result<Option<Self>> {
        let mut buf = [0; 4];
        input.read_exact(&mut buf)?;
        let n = u32::from_le_bytes(buf) as usize;
        if n == 0 {
            return Ok(None);
        }
        ensure!(n <= 64 * 1024 * 1024, "oversize sort key");
        let mut key = vec![0u8; n];
        input.read_exact(&mut key)?;
        input.read_exact(&mut buf)?;
        let doc = u32::from_le_bytes(buf);
        input.read_exact(&mut buf)?;
        Ok(Some(Row {
            key: String::from_utf8(key)?,
            doc,
            score: u32::from_le_bytes(buf),
        }))
    }
}
struct Reader {
    path: PathBuf,
    input: FrameDecoder<BufReader<File>>,
}
fn merge<T: Record>(paths: Vec<PathBuf>, mut emit: impl FnMut(T) -> Result<()>) -> Result<()> {
    let mut heap = BinaryHeap::new();
    let mut readers = Vec::new();
    for (i, path) in paths.into_iter().enumerate() {
        let mut r = Reader {
            input: FrameDecoder::new(BufReader::new(File::open(&path)?)),
            path,
        };
        if let Some(row) = T::read(&mut r.input)? {
            heap.push(Reverse((row, i)));
        }
        readers.push(Some(r));
    }
    while let Some(mut head) = heap.peek_mut() {
        let Reverse((row, i)) = &mut *head;
        let i = *i;
        if let Some(next) = T::read(&mut readers[i].as_mut().unwrap().input)? {
            emit(std::mem::replace(row, next))?;
        } else {
            let Reverse((last, _)) = std::collections::binary_heap::PeekMut::pop(head);
            emit(last)?;
            let r = readers[i].take().unwrap();
            drop(r.input);
            fs::remove_file(r.path)?;
        }
    }
    Ok(())
}

pub(crate) type Runs = External<Row>;
impl Runs {
    pub fn push(&mut self, key: String, doc: u32, score: u32) -> Result<()> {
        ensure!(!key.is_empty(), "empty posting key");
        self.insert(Row { key, doc, score })
    }
    pub fn drain(self, mut emit: impl FnMut(String, u32, u32) -> Result<()>) -> Result<()> {
        self.consume(|row| emit(row.key, row.doc, row.score))
    }
}

pub(crate) struct External<T> {
    dir: PathBuf,
    mem: Vec<T>,
    bytes: usize,
    paths: Vec<PathBuf>,
}
impl<T: Record + Send> External<T> {
    pub fn new(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            mem: Vec::new(),
            bytes: 0,
            paths: Vec::new(),
        })
    }
    pub fn insert(&mut self, row: T) -> Result<()> {
        self.bytes += row.bytes();
        self.mem.push(row);
        if self.bytes >= 64 * 1024 * 1024 {
            self.flush()?;
        }
        Ok(())
    }
    pub(crate) fn flush(&mut self) -> Result<()> {
        if self.mem.is_empty() {
            return Ok(());
        }
        self.mem.par_sort_unstable();
        let path = self.dir.join(format!("{}.lz4", self.paths.len()));
        let mut writer = FrameEncoder::new(BufWriter::new(File::create(&path)?));
        for row in &self.mem {
            row.write(&mut writer)?;
        }
        writer.write_all(T::END)?;
        writer.finish()?.flush()?;
        self.paths.push(path);
        self.mem.clear();
        self.bytes = 0;
        Ok(())
    }
    pub fn consume(mut self, mut emit: impl FnMut(T) -> Result<()>) -> Result<()> {
        // A single run already fits in the sort budget. Consume it directly
        // instead of writing and re-reading an LZ4 frame per reducer.
        if self.paths.is_empty() {
            self.mem.par_sort_unstable();
            for row in self.mem {
                emit(row)?;
            }
            fs::remove_dir(&self.dir)?;
            return Ok(());
        }
        self.flush()?;
        drop(self.mem);
        let mut paths = self.paths;
        let mut level = 0;
        while paths.len() > 64 {
            let mut next = vec![];
            for (i, group) in paths.chunks(64).enumerate() {
                let path = self.dir.join(format!("merged_{level}_{i}.lz4"));
                let mut writer = FrameEncoder::new(BufWriter::new(File::create(&path)?));
                merge::<T>(group.to_vec(), |row| row.write(&mut writer))?;
                writer.write_all(T::END)?;
                writer.finish()?.flush()?;
                next.push(path);
            }
            paths = next;
            level += 1;
        }
        merge(paths, emit)?;
        fs::remove_dir(&self.dir)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_memory_and_many_spilled_runs_have_the_same_order() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let run = |spill| -> Result<Vec<_>> {
            let mut runs = Runs::new(tmp.path().join("test"))?;
            for i in (0..135).rev() {
                let key = ["rue", "rue de la paix", "𐐀", "\u{e100}", "école"][i % 5];
                runs.push(key.to_owned(), (i % 13) as u32, i as u32)?;
                if spill && i % 2 == 0 {
                    runs.flush()?;
                }
            }
            let mut rows = vec![];
            runs.drain(|key, doc, score| {
                rows.push((key, doc, score));
                Ok(())
            })?;
            Ok(rows)
        };
        let expected = run(false)?;
        assert_eq!(expected.len(), 135);
        assert_eq!(run(true)?, expected);
        Ok(())
    }
}

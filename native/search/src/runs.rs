//! A bounded external merge for postings, authority keys and global document
//! frequencies. Keys compare as UTF-16, including supplementary characters.
//! Truncated or malformed runs abort the build before publication.
use anyhow::{ensure, Result};
use lz4_flex::frame::{FrameDecoder, FrameEncoder};
use std::{
    cmp::{Ordering, Reverse},
    collections::BinaryHeap,
    fs::{self, File},
    io::{BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

#[derive(Eq, PartialEq)]
struct Row {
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
struct Writer(FrameEncoder<BufWriter<File>>);
impl Writer {
    fn new(path: &Path) -> Result<Self> {
        Ok(Self(FrameEncoder::new(BufWriter::new(File::create(path)?))))
    }
    fn row(&mut self, row: &Row) -> Result<()> {
        self.0
            .write_all(&u32::try_from(row.key.len())?.to_le_bytes())?;
        self.0.write_all(row.key.as_bytes())?;
        self.0.write_all(&row.doc.to_le_bytes())?;
        self.0.write_all(&row.score.to_le_bytes())?;
        Ok(())
    }
    fn finish(mut self) -> Result<()> {
        self.0.write_all(&0u32.to_le_bytes())?;
        self.0.finish()?.flush()?;
        Ok(())
    }
}
struct Reader {
    path: PathBuf,
    input: FrameDecoder<BufReader<File>>,
}
impl Reader {
    fn read(&mut self) -> Result<Option<Row>> {
        let mut buf = [0; 4];
        self.input.read_exact(&mut buf)?;
        let n = u32::from_le_bytes(buf) as usize;
        if n == 0 {
            return Ok(None);
        }
        ensure!(n <= 64 * 1024 * 1024, "oversize sort key");
        let mut key = vec![0u8; n];
        self.input.read_exact(&mut key)?;
        self.input.read_exact(&mut buf)?;
        let doc = u32::from_le_bytes(buf);
        self.input.read_exact(&mut buf)?;
        Ok(Some(Row {
            key: String::from_utf8(key)?,
            doc,
            score: u32::from_le_bytes(buf),
        }))
    }
}
fn merge(paths: Vec<PathBuf>, mut emit: impl FnMut(Row) -> Result<()>) -> Result<()> {
    let mut heap = BinaryHeap::new();
    let mut readers = Vec::new();
    for (i, path) in paths.into_iter().enumerate() {
        let mut r = Reader {
            input: FrameDecoder::new(BufReader::new(File::open(&path)?)),
            path,
        };
        if let Some(row) = r.read()? {
            heap.push(Reverse((row, i)));
        }
        readers.push(Some(r));
    }
    while let Some(Reverse((row, i))) = heap.pop() {
        emit(row)?;
        if let Some(row) = readers[i].as_mut().unwrap().read()? {
            heap.push(Reverse((row, i)));
        } else {
            let r = readers[i].take().unwrap();
            drop(r.input);
            fs::remove_file(r.path)?;
        }
    }
    Ok(())
}

pub struct Runs {
    dir: PathBuf,
    mem: Vec<Row>,
    bytes: usize,
    paths: Vec<PathBuf>,
}
impl Runs {
    pub fn new(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            mem: Vec::new(),
            bytes: 0,
            paths: Vec::new(),
        })
    }
    pub fn push(&mut self, key: String, doc: u32, score: u32) -> Result<()> {
        ensure!(!key.is_empty(), "empty posting key");
        self.bytes += key.capacity() + 48;
        self.mem.push(Row { key, doc, score });
        if self.bytes >= 64 * 1024 * 1024 {
            self.flush()?;
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        if self.mem.is_empty() {
            return Ok(());
        }
        self.mem.sort_unstable();
        let path = self.dir.join(format!("{}.lz4", self.paths.len()));
        let mut writer = Writer::new(&path)?;
        for row in &self.mem {
            writer.row(row)?;
        }
        writer.finish()?;
        self.paths.push(path);
        self.mem.clear();
        self.bytes = 0;
        Ok(())
    }
    pub fn drain(mut self, mut emit: impl FnMut(String, u32, u32) -> Result<()>) -> Result<()> {
        self.flush()?;
        drop(self.mem);
        let mut paths = self.paths;
        let mut level = 0;
        while paths.len() > 64 {
            let mut next = vec![];
            for (i, group) in paths.chunks(64).enumerate() {
                let path = self.dir.join(format!("merged_{level}_{i}.lz4"));
                let mut writer = Writer::new(&path)?;
                merge(group.to_vec(), |row| writer.row(&row))?;
                writer.finish()?;
                next.push(path);
            }
            paths = next;
            level += 1;
        }
        merge(paths, |row| emit(row.key, row.doc, row.score))?;
        fs::remove_dir(&self.dir)?;
        Ok(())
    }
}

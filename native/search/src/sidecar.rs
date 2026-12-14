//! Private streaming suggestion index. Adjacent keys share a byte prefix
//! (which can end inside a UTF-8 codepoint). Legacy JSONL stays readable.
use anyhow::{ensure, Context, Result};
use flate2::{read::MultiGzDecoder, write::GzEncoder, Compression};
use serde_json::{json, Value};
use std::{
    fs::File,
    io::{BufRead, BufReader, BufWriter, Read, Write},
    path::Path,
};

const MAGIC: &[u8; 5] = b"RFSG\x01";
const MAX: usize = 16 << 20;
const CURRENT: &str = "suggest.rfsg.gz";
const LEGACY: &str = "suggest.jsonl.gz";
pub fn name(dir: &Path) -> &'static str {
    if dir.join(CURRENT).is_file() {
        CURRENT
    } else {
        LEGACY
    }
}

fn put(mut n: u64, out: &mut Vec<u8>) {
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8)
}
fn get(src: &mut impl Read) -> Result<u64> {
    let mut n = 0;
    for shift in (0..=63).step_by(7) {
        let mut b = [0];
        src.read_exact(&mut b)?;
        ensure!(shift < 63 || b[0] <= 1, "suggestion integer overflow");
        n |= u64::from(b[0] & 127) << shift;
        if b[0] < 128 {
            return Ok(n);
        }
    }
    anyhow::bail!("bad suggestion integer")
}
pub(crate) struct Writer {
    out: GzEncoder<BufWriter<File>>,
    binary: bool,
    previous: Vec<u8>,
    header: Vec<u8>,
}
impl Writer {
    pub(crate) fn create(dir: &Path, binary: bool) -> Result<Self> {
        let f = File::create(dir.join(if binary { CURRENT } else { LEGACY }))?;
        let mut out = GzEncoder::new(BufWriter::new(f), Compression::fast());
        if binary {
            out.write_all(MAGIC)?
        }
        Ok(Self {
            out,
            binary,
            previous: vec![],
            header: Vec::with_capacity(50),
        })
    }
    pub(crate) fn push(&mut self, key: &str, weight: u64, count: u64, doc: u64) -> Result<()> {
        if !self.binary {
            serde_json::to_writer(&mut self.out, &(key, weight, count, doc))?;
            self.out.write_all(b"\n")?;
            return Ok(());
        }
        let b = key.as_bytes();
        ensure!(b.len() <= MAX, "oversized suggestion key");
        let common = self
            .previous
            .iter()
            .zip(b)
            .take_while(|(a, b)| a == b)
            .count();
        self.header.clear();
        for n in [common as u64, (b.len() - common) as u64, weight, count, doc] {
            put(n, &mut self.header);
        }
        self.header.extend(&b[common..]);
        self.out.write_all(&self.header)?;
        self.previous.clear();
        self.previous.extend(b);
        Ok(())
    }
    pub(crate) fn finish(self) -> Result<()> {
        self.out.finish()?.flush()?;
        Ok(())
    }
}
pub struct Rows {
    src: BufReader<MultiGzDecoder<BufReader<File>>>,
    binary: bool,
    buf: Vec<u8>,
}
impl Rows {
    pub fn open(dir: &Path, file: &str) -> Result<Self> {
        let file = if file == LEGACY { name(dir) } else { file };
        let path = dir.join(file);
        let input = File::open(&path).with_context(|| path.display().to_string())?;
        let mut src = BufReader::new(MultiGzDecoder::new(BufReader::new(input)));
        if file == CURRENT {
            let mut magic = [0; 5];
            src.read_exact(&mut magic)?;
            ensure!(&magic == MAGIC, "invalid suggestion header");
        }
        Ok(Self {
            src,
            binary: file == CURRENT,
            buf: vec![],
        })
    }
    pub fn advance(&mut self) -> Result<Option<Value>> {
        if self.src.fill_buf()?.is_empty() {
            return Ok(None);
        }
        if !self.binary {
            self.buf.clear();
            self.src.read_until(b'\n', &mut self.buf)?;
            return Ok(Some(serde_json::from_slice(&self.buf)?));
        }
        let prefix = usize::try_from(get(&mut self.src)?)?;
        let len = usize::try_from(get(&mut self.src)?)?;
        ensure!(
            prefix <= self.buf.len() && len <= MAX - prefix,
            "invalid suggestion key length"
        );
        let weight = get(&mut self.src)?;
        let count = get(&mut self.src)?;
        let doc = get(&mut self.src)?;
        self.buf.resize(prefix + len, 0);
        self.src.read_exact(&mut self.buf[prefix..])?;
        Ok(Some(json!([
            std::str::from_utf8(&self.buf)?,
            weight,
            count,
            doc
        ])))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_formats_unicode_and_truncation() -> Result<()> {
        for compact in [false, true] {
            let d = tempfile::tempdir()?;
            let mut writer = Writer::create(d.path(), compact)?;
            let keys = ["s|Mün\0München", "s|Mû\0Mû", "s|東京\0東京", "s|x"];
            for k in keys {
                writer.push(k, u64::MAX, 234, 0)?
            }
            writer.finish()?;
            let mut r = Rows::open(d.path(), LEGACY)?;
            for k in keys {
                assert_eq!(r.advance()?, Some(json!([k, u64::MAX, 234, 0])))
            }
            assert!(r.advance()?.is_none());
            let path = d.path().join(name(d.path()));
            let len = path.metadata()?.len();
            File::options().write(true).open(&path)?.set_len(len - 5)?;
            let mut r = Rows::open(d.path(), LEGACY)?;
            while let Ok(row) = r.advance() {
                ensure!(row.is_some(), "accepted truncated stream")
            }
        }
        Ok(())
    }
}

//! RFPC display columns embedded in RFGL spatial leaves. Read immutable
//! document packs sequentially and bucket their compressed members by KD
//! position. Only the current leaf is inflated. This avoids retaining every
//! JSON payload or issuing a random disk read for every point.
use crate::binary::Encode;
use anyhow::{ensure, Context, Result};
use libdeflater::Decompressor;
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
};
pub const FIELDS: &[&str] = &[
    "id",
    "title",
    "name",
    "address",
    "house_number",
    "street",
    "unit",
    "suburb",
    "city",
    "district",
    "state",
    "postcode",
    "country",
    "url",
    "category",
    "source",
    "type",
    "lat",
    "lon",
    "bbox",
    "address_count",
    "sample_count",
    "population",
    "prominence",
    "details",
    "geometry",
];

pub(crate) fn value(data: &mut Vec<u8>, v: &Value) -> Result<()> {
    match v {
        Value::Null => data.push(0),
        Value::Bool(false) => data.push(1),
        Value::Bool(true) => data.push(2),
        Value::Number(n) => {
            data.push(3);
            data.extend(n.as_f64().context("invalid number")?.to_le_bytes());
        }
        Value::String(s) => {
            data.push(4);
            data.text(s);
        }
        Value::Array(v) if v.iter().all(Value::is_string) => {
            data.push(5);
            data.var(v.len());
            for s in v {
                data.text(s.as_str().unwrap());
            }
        }
        _ => {
            data.push(6);
            data.text(&serde_json::to_string(v)?);
        }
    }
    Ok(())
}

pub struct Capsules {
    temp: tempfile::TempDir,
    next_bucket: usize,
    batch: Vec<(u32, usize, Vec<u8>)>,
    decoder: Decompressor,
    raw: Vec<u8>,
}
impl Capsules {
    pub fn new(
        dir: &Path,
        pointers: &Value,
        docs: impl ExactSizeIterator<Item = u32>,
    ) -> Result<Self> {
        let temp = tempfile::Builder::new()
            .prefix("spatial-")
            .tempdir_in(dir.join("_build"))?;
        let size = docs.len().div_ceil(128).max(128 * 1024);
        let mut buckets = (0..docs.len().div_ceil(size))
            .map(|i| File::create(temp.path().join(i.to_string())).map(BufWriter::new))
            .collect::<std::io::Result<Vec<_>>>()?;
        let count = pointers["count"]
            .as_u64()
            .context("missing document count")? as usize;
        let mut positions = vec![u32::MAX; count];
        for (pos, doc) in docs.enumerate() {
            positions[doc as usize] = pos as u32;
        }
        let mut table = BufReader::new(File::open(
            dir.join(pointers["file"].as_str().context("missing pointer file")?),
        )?);
        table.seek(SeekFrom::Start(
            pointers["dataOffset"]
                .as_u64()
                .context("missing document offset")?,
        ))?;
        let mut current = None;
        let mut pack = usize::MAX;
        let mut member = vec![];
        let [pack_width, offset_width, length_width, raw_width] =
            ["pack", "offset", "length", "logicalLength"]
                .map(|key| pointers["widths"][key].as_u64().unwrap_or(0) as usize);
        let widths = [pack_width, offset_width, length_width, raw_width];
        ensure!(
            widths.iter().all(|w| matches!(w, 1 | 2 | 4)),
            "invalid pointer width"
        );
        let stride = widths.iter().sum::<usize>() + 32;
        ensure!(pointers["recordBytes"] == stride, "invalid pointer stride");
        let mut record = vec![0u8; stride];
        let read = |field: &[u8]| {
            let mut buf = [0u8; 4];
            buf[..field.len()].copy_from_slice(field);
            u32::from_le_bytes(buf)
        };
        let start = pack_width + offset_width;
        let end = start + length_width;
        for pos in positions {
            table.read_exact(&mut record)?;
            let ordinal = read(&record[..pack_width]) as usize;
            if pack != ordinal {
                pack = ordinal;
                let name = pointers["pack_table"][pack]
                    .as_str()
                    .context("invalid pack")?;
                current = Some(BufReader::with_capacity(
                    128 * 1024,
                    File::open(dir.join("docs/packs").join(name))?,
                ));
            }
            let n = read(&record[start..end]) as usize;
            member.resize(n, 0);
            current.as_mut().unwrap().read_exact(&mut member)?;
            if pos != u32::MAX {
                let out = &mut buckets[pos as usize / size];
                out.write_all(&pos.to_le_bytes())?;
                out.write_all(&(n as u32).to_le_bytes())?;
                out.write_all(&read(&record[end..end + raw_width]).to_le_bytes())?;
                out.write_all(&member)?;
            }
        }
        for mut writer in buckets {
            writer.flush()?;
        }
        Ok(Self {
            temp,
            next_bucket: 0,
            batch: vec![],
            decoder: Decompressor::new(),
            raw: vec![],
        })
    }
    fn refill(&mut self) -> Result<()> {
        let path = self.temp.path().join(self.next_bucket.to_string());
        let mut input = BufReader::new(File::open(&path)?);
        while !input.fill_buf()?.is_empty() {
            let mut row = [0u8; 12];
            input.read_exact(&mut row)?;
            let pos = u32::from_le_bytes(row[..4].try_into()?);
            let len = u32::from_le_bytes(row[4..8].try_into()?);
            let raw = u32::from_le_bytes(row[8..].try_into()?);
            let mut member = vec![0; len as usize];
            input.read_exact(&mut member)?;
            self.batch.push((pos, raw as usize, member));
        }
        drop(input);
        fs::remove_file(path)?;
        self.next_bucket += 1;
        self.batch
            .sort_unstable_by_key(|row| std::cmp::Reverse(row.0));
        Ok(())
    }
    pub fn encode(&mut self, docs: impl Iterator<Item = u32>, data: &mut Vec<u8>) -> Result<()> {
        let mut rows = vec![];
        for doc in docs {
            if self.batch.is_empty() {
                self.refill()?;
            }
            let (_, len, member) = self.batch.pop().context("missing geo record")?;
            self.raw.resize(len, 0);
            ensure!(
                self.decoder.gzip_decompress(&member, &mut self.raw)? == len,
                "short document"
            );
            let row: Value = serde_json::from_slice(&self.raw)?;
            ensure!(row["index"] == doc, "spatial document mismatch");
            rows.push(row);
        }
        data.extend(b"RFPC");
        data.seq(&[1, rows.len(), FIELDS.len()]);
        for &key in FIELDS {
            for row in &rows {
                value(data, &row[key])?;
            }
        }
        Ok(())
    }
}

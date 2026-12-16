//! Hilbert order within 96-row windows. All supported page sizes divide 96.
//! Keep logical IDs unchanged; write inverse permutations next to each window's
//! pointers so hydration needs no additional network round trip.
use super::Store;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{BufReader, BufWriter, Read, Seek, Write},
    path::Path,
};

const WINDOW: usize = 96;
fn hilbert(doc: &Value) -> u64 {
    let (Some(lat), Some(lon)) = (doc["lat"].as_f64(), doc["lon"].as_f64()) else {
        return u64::MAX;
    };
    // E7 precision fits in a u32 on both axes. Rotate the remaining
    // low bits for the next quadrant; arithmetic never uses floating ranks.
    let mut x = ((lon + 180.) * 1e7).round() as u32;
    let mut y = ((lat + 90.) * 1e7).round() as u32;
    let mut code = 0;
    for i in (0..32).rev() {
        let a = (x >> i) & 1;
        let b = (y >> i) & 1;
        code = (code << 2) | u64::from((3 * a) ^ b);
        if b == 0 {
            if a == 1 {
                x = !x;
                y = !y;
            }
            std::mem::swap(&mut x, &mut y);
        }
    }
    code
}

pub(super) struct Order {
    rows: Vec<(u64, usize, Value, Option<u32>)>,
    ranks: BufWriter<File>,
}

impl Order {
    pub(super) fn new(dir: &Path) -> Result<Self> {
        Ok(Self {
            rows: Vec::with_capacity(WINDOW),
            ranks: BufWriter::new(tempfile::tempfile_in(dir.join("_build"))?),
        })
    }
    pub(super) fn push(
        &mut self,
        doc: &Value,
        extra: Option<u32>,
        store: &mut Store,
    ) -> Result<()> {
        // Geometry and details can be large. Retain only columns used by the
        // primary writer; the separate sidecar remains in logical order.
        let fields = &store
            .pages
            .as_ref()
            .context("spatial order requires document pages")?
            .fields;
        let mut display = serde_json::Map::new();
        for &key in fields {
            if let Some(value) = doc.get(key) {
                display.insert(key.to_owned(), value.clone());
            }
        }
        self.rows
            .push((hilbert(doc), self.rows.len(), Value::Object(display), extra));
        if self.rows.len() == WINDOW {
            self.flush(store)?;
        }
        Ok(())
    }
    pub(super) fn flush(&mut self, store: &mut Store) -> Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        self.rows.sort_unstable_by_key(|r| (r.0, r.1));
        let mut ranks = [0u8; WINDOW];
        for (rank, (_, index, doc, extra)) in self.rows.drain(..).enumerate() {
            ranks[index] = rank as u8;
            store.add(&doc, extra)?;
        }
        self.ranks.write_all(&ranks)?;
        Ok(())
    }
    pub(super) fn finish(self, dir: &Path, pages: &mut Value, total: usize) -> Result<()> {
        let mut ranks = self.ranks.into_inner()?;
        ranks.rewind()?;
        let mut ranks = BufReader::new(ranks);
        let mut segments = vec![(0usize, pages["page_size"].as_u64().unwrap() as usize)];
        if let Some(rows) = pages["segments"].as_array() {
            segments = rows
                .iter()
                .map(|r| {
                    (
                        r["start"].as_u64().unwrap() as usize,
                        r["page_size"].as_u64().unwrap() as usize,
                    )
                })
                .collect();
        }
        let table = &mut pages["pointers"];
        let stride = table["recordBytes"].as_u64().unwrap() as usize;
        let old = dir.join(table["file"].as_str().unwrap());
        let mut raw = BufReader::new(File::open(&old)?);
        let tmp = old.with_extension("spatial");
        let mut out = BufWriter::new(File::create(&tmp)?);
        let mut header = vec![0; table["dataOffset"].as_u64().unwrap() as usize];
        raw.read_exact(&mut header)?;
        header[..4].copy_from_slice(b"RFHS");
        header[4] = 2;
        out.write_all(&header)?;
        let mut sha = Sha256::new();
        sha.update(&header);
        let mut blocks = 0;
        let mut frame = Vec::new();
        for (i, &(start, size)) in segments.iter().enumerate() {
            ensure!(WINDOW.is_multiple_of(size));
            let end = segments.get(i + 1).map_or(total, |s| s.0);
            for first in (start..end).step_by(WINDOW) {
                let count = WINDOW.min(end - first).div_ceil(size);
                frame.resize(WINDOW + count * stride, 0);
                ranks.read_exact(&mut frame[..WINDOW])?;
                raw.read_exact(&mut frame[WINDOW..])?;
                let digest = Sha256::new()
                    .chain_update((first as u64).to_le_bytes())
                    .chain_update(&frame)
                    .finalize();
                out.write_all(&frame)?;
                out.write_all(&digest[..8])?;
                sha.update(&frame);
                sha.update(&digest[..8]);
                blocks += 1;
            }
        }
        ensure!(
            raw.read(&mut [0])? == 0 && ranks.read(&mut [0])? == 0,
            "spatial pointer count mismatch"
        );
        let digest = hex::encode(sha.finalize());
        let name = format!("docs/pages/0000.{}.bin.gz", &digest[..24]);
        out.flush()?;
        drop(out);
        drop(raw);
        fs::rename(tmp, dir.join(&name))?;
        fs::remove_file(old)?;
        table["file"] = json!(name);
        table["bytes"] = json!(table["bytes"].as_u64().unwrap() + blocks * (WINDOW as u64 + 8));
        table["content_hash"] = json!(digest);
        table["order"] = json!("hilbert-96-v2");
        table["format"] = json!("rfhilbertptr-v2");
        table["version"] = json!(2);
        pages["encoding"] = json!(format!(
            "spatial-v2+{}",
            pages["encoding"].as_str().unwrap()
        ));
        pages["spatial_rows"] = json!(total);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docs::Docs;
    use std::collections::HashSet;

    #[test]
    fn windows_end_at_civic_boundary_and_preserve_logical_ordinals() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::create_dir(dir.path().join("_build"))?;
        let config = json!({"docPageSize":8,"adaptiveDocPages":true,"mixedDocPages":true,"osmDocs":103,"spatialPagesV2":true});
        let mut docs = Docs::new(dir.path(), &config)?;
        for i in 0..239 {
            docs.add(&json!({"id":format!("node/{i}"), "lat":45.0+f64::from(i*17%103)*0.001,"lon":-73.0}),i)?;
        }
        let manifest = docs.finish(dir.path(), 239)?;
        let pages = &manifest["pages"];
        assert_eq!(pages["encoding"], "spatial-v2+rfdocpagecols-v1");
        let table = &pages["pointers"];
        let bytes = fs::read(dir.path().join(table["file"].as_str().unwrap()))?;
        assert_eq!(table["bytes"], bytes.len());
        assert_eq!(table["content_hash"], hex::encode(Sha256::digest(&bytes)));
        let stride = table["recordBytes"].as_u64().unwrap() as usize;
        let mut offset = table["dataOffset"].as_u64().unwrap() as usize;
        for (start, count, segment) in [(0u64, 96usize, 0), (96, 7, 0), (103, 96, 1), (199, 40, 1)]
        {
            let size = pages["segments"][segment]["page_size"].as_u64().unwrap() as usize;
            let end = offset + WINDOW + count.div_ceil(size) * stride;
            let rank = &bytes[offset..offset + count];
            assert_eq!(
                rank.iter().copied().collect::<HashSet<_>>(),
                (0..count as u8).collect()
            );
            if count == 96 {
                assert!(rank.windows(2).any(|w| w[0] > w[1]));
            }
            let digest = Sha256::new()
                .chain_update(start.to_le_bytes())
                .chain_update(&bytes[offset..end])
                .finalize();
            assert_eq!(&bytes[end..end + 8], &digest[..8]);
            offset = end + 8;
        }
        assert_eq!(offset, bytes.len());
        Ok(())
    }
}

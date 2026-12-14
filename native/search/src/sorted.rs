//! External numeric sort. Documents with no value are deliberately omitted.
//! The numeric bit pattern becomes an order-preserving, fixed-length key
//! so the same bounded run merger can be used for all four reducers.
use crate::{
    binary::{object, Encode, Packs},
    runs::Runs,
};
use anyhow::Result;
use serde_json::{json, Value};
use std::path::Path;

const SIZE: usize = 512;
fn key(value: f64) -> String {
    let n = value.to_bits();
    let bits = if n >> 63 == 1 { !n } else { n ^ (1 << 63) };
    format!("{bits:016x}")
}
fn decode(k: &str) -> Result<f64> {
    let bits = u64::from_str_radix(k, 16)?;
    Ok(f64::from_bits(if bits >> 63 == 0 {
        !bits
    } else {
        bits ^ (1 << 63)
    }))
}
pub struct NumericSort([Runs; 2]);
impl NumericSort {
    pub fn new(dir: &Path) -> Result<Self> {
        Ok(Self([
            Runs::new(dir.join("population"))?,
            Runs::new(dir.join("prominence"))?,
        ]))
    }
    pub fn add(&mut self, doc: u32, index: usize, value: f64) -> Result<()> {
        if index < 2 && value.is_finite() {
            self.0[index].push(key(if value == 0. { 0. } else { value }), doc, 0)?;
        }
        Ok(())
    }
    pub fn finish(self, dir: &Path, manifest: &mut Value) -> Result<()> {
        let mut packs = Packs::new(dir.join("doc-values/sorted-packs"))?;
        let mut directories = vec![];
        for ((name, ty), runs) in [("population", "int"), ("prominence", "double")]
            .into_iter()
            .zip(self.0)
        {
            let mut rows: Vec<(u32, f64)> = vec![];
            let mut entries = vec![];
            let (mut start, mut pages) = (0, 0);
            let mut flush = |rows: &mut Vec<(u32, f64)>| -> Result<()> {
                if rows.is_empty() {
                    return Ok(());
                }
                let min = rows[0].1;
                let max = rows.last().unwrap().1;
                let mut b = b"RFDV".to_vec();
                b.var(1);
                b.text(name);
                b.text("number");
                b.text(ty);
                b.seq(&[start, rows.len(), 1, 8, 4]);
                b.extend(min.to_le_bytes());
                for &(_, v) in rows.iter() {
                    b.extend(v.to_le_bytes());
                }
                for &(doc, _) in rows.iter() {
                    b.extend(doc.to_le_bytes());
                }
                entries.seq(&[start, rows.len()]);
                entries.extend(min.to_le_bytes());
                entries.extend(max.to_le_bytes());
                packs.append(&b)?.encode(&mut entries, true);
                start += rows.len();
                pages += 1;
                rows.clear();
                Ok(())
            };
            runs.drain(|k, doc, _| {
                rows.push((doc, decode(&k)?));
                if rows.len() >= SIZE {
                    flush(&mut rows)?;
                }
                Ok(())
            })?;
            flush(&mut rows)?;
            if start > 0 {
                directories.push((name, ty, start, pages, entries));
            }
        }
        let files = packs.finish()?;
        let mut fields = json!({});
        for (name, ty, total, pages, entries) in directories {
            let mut b = b"RFDT".to_vec();
            b.var(1);
            b.text(name);
            b.text("number");
            b.text(ty);
            b.seq(&[SIZE, total, files.len()]);
            for file in &files {
                b.text(file);
            }
            b.seq(&[0, pages]);
            b.extend(entries);
            let (file, hash, n) = object(dir, &format!("doc-values/sorted/{name}"), &b)?;
            fields[name] = json!({"name":name,"kind":"number","type":ty,"total":total,"page_size":SIZE,"pages":pages,
                "directory":{"format":"rfdocvaluesortdir-v1","compression":"gzip-member","file":file,"content_hash":hash,"immutable":true,"bytes":n,"logical_bytes":b.len()},"summary_fields":[]});
        }
        manifest["doc_value_sorted"] = json!({"storage":"range-pack-v1","compression":"gzip-member","missing_values":"omitted","directory_format":"rfdocvaluesortdir-v1","page_format":"rfdocvaluesortpage-v1","page_size":SIZE,"fields":fields});
        manifest["features"]["docValueSorted"] = json!(true);
        Ok(())
    }
}

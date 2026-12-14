//! External numeric sort. Documents with no value are deliberately omitted.
//! The order-preserving key is a u64. Each spilled pair occupies 12 bytes
//! before LZ4 compression and never allocates a string.
use crate::{
    binary::{object, Encode, Packs},
    runs::{External, Record},
};
use anyhow::Result;
use serde_json::{json, Value};
use std::path::Path;

const SIZE: usize = 512;
#[derive(PartialEq, Eq, PartialOrd, Ord, Debug, Clone, Copy)]
struct Number {
    key: u64,
    doc: u32,
}
impl Number {
    const SIGN: u64 = 1 << 63;
    fn new(doc: u32, value: f64) -> Self {
        // Both signs of zero are equivalent. Ties always break by doc id.
        let n = if value == 0. { 0 } else { value.to_bits() };
        let key = if n & Self::SIGN != 0 {
            !n
        } else {
            n ^ Self::SIGN
        };
        Self { key, doc }
    }
    fn value(self) -> f64 {
        f64::from_bits(if self.key & Self::SIGN == 0 {
            !self.key
        } else {
            self.key ^ Self::SIGN
        })
    }
}
impl Record for Number {
    // The all-zero transformed key would decode as NaN, which is excluded.
    const END: &'static [u8] = &[0; 12];
    fn write(&self, out: &mut impl std::io::Write) -> Result<()> {
        let mut bytes = [0u8; 12];
        bytes[..8].copy_from_slice(&self.key.to_le_bytes());
        bytes[8..].copy_from_slice(&self.doc.to_le_bytes());
        out.write_all(&bytes)?;
        Ok(())
    }
    fn read(input: &mut impl std::io::Read) -> Result<Option<Self>> {
        let mut bytes = [0u8; 12];
        input.read_exact(&mut bytes)?;
        Ok(if bytes == Self::END {
            None
        } else {
            Some(Self {
                key: u64::from_le_bytes(bytes[..8].try_into()?),
                doc: u32::from_le_bytes(bytes[8..].try_into()?),
            })
        })
    }
}
pub struct NumericSort([External<Number>; 2]);
impl NumericSort {
    pub fn new(dir: &Path) -> Result<Self> {
        Ok(Self([
            External::new(dir.join("population"))?,
            External::new(dir.join("prominence"))?,
        ]))
    }
    pub fn add(&mut self, doc: u32, index: usize, value: f64) -> Result<()> {
        if index < 2 && value.is_finite() {
            self.0[index].insert(Number::new(doc, value))?;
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
            runs.consume(|row| {
                rows.push((row.doc, row.value()));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_records_sort_spills_exactly_and_break_ties_by_id() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut runs = External::new(temp.path().join("binary"))?;
        let mut expected = vec![];
        let values = [
            f64::MAX,
            0.,
            -0.,
            f64::MIN,
            -0.01,
            100.0,
            f64::from_bits(1),
            -f64::from_bits(1),
            100.0,
            7.5,
            7.500000000000001,
        ];
        for doc in (0u32..169).rev() {
            let value = values[doc as usize % values.len()];
            let row = Number::new(doc, value);
            assert_eq!(row.value(), value);
            let mut bytes = vec![];
            row.write(&mut bytes)?;
            assert_eq!(bytes.len(), 12);
            assert_eq!(Number::read(&mut bytes.as_slice())?, Some(row));
            assert!(Number::read(&mut &bytes[..11]).is_err());
            runs.insert(row)?;
            if doc % 2 == 0 {
                runs.flush()?;
            }
            expected.push((doc, value));
        }
        expected.sort_by(|&(a, x), &(b, y)| x.partial_cmp(&y).unwrap().then(a.cmp(&b)));
        let mut actual = vec![];
        runs.consume(|row| {
            actual.push((row.doc, row.value()));
            Ok(())
        })?;
        assert_eq!(actual, expected);
        Ok(())
    }
}

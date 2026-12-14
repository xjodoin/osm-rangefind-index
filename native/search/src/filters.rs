//! Retain only two small facet codes per place. On multivalued rows the
//! affected fast path is disabled; exact doc-value filters still apply.
use crate::binary::{object, Encode, Packs};
use anyhow::Result;
use serde_json::{json, Value};
use std::path::Path;
const FIELDS: [&str; 2] = ["category", "type"];
#[derive(Default)]
pub struct Filters {
    codes: Vec<[u16; 2]>,
    pub active: [bool; 2],
    words: [usize; 2],
    top: [Vec<u16>; 2],
}
impl Filters {
    pub fn new() -> Self {
        Self {
            active: [true; 2],
            ..Default::default()
        }
    }
    pub fn add(&mut self, codes: [Option<u16>; 2]) {
        for (i, c) in codes.iter().enumerate() {
            self.active[i] &= c.is_some();
        }
        self.codes.push(codes.map(Option::unwrap_or_default))
    }
    pub fn kind(&self, doc: u32) -> u16 {
        self.codes[doc as usize][1]
    }
    pub fn types(&self) -> &[u16] {
        &self.top[1]
    }
    pub fn summary(&self, docs: impl Iterator<Item = u32>, out: &mut Vec<u8>) {
        let mut words = [[0u32; 64]; 2];
        for doc in docs {
            for (i, code) in self.codes[doc as usize].into_iter().enumerate() {
                if self.words[i] > 0 && code > 0 {
                    words[i][code as usize / 32] |= 1 << (code % 32);
                }
            }
        }
        for (n, array) in self.words.iter().zip(words) {
            for &word in &array[..*n] {
                out.var(word as usize);
            }
        }
    }
    pub fn summaries(&self) -> bool {
        self.words != [0, 0]
    }
    pub fn publish(&mut self, dir: &Path, manifest: &mut Value) -> Result<()> {
        let mut packs = Packs::new(dir.join("filter-bitmaps/packs"))?;
        let mut fields = json!({});
        let mut filters = vec![];
        let total = self.codes.len();
        for (i, &name) in FIELDS.iter().enumerate() {
            if !self.active[i] {
                continue;
            }
            let size = manifest["facets"][name]["count"].as_u64().unwrap() as usize;
            let words = size.div_ceil(32);
            if words <= 64 {
                self.words[i] = words;
                filters.push(json!({"name":name,"kind":"facet","words":words}));
            }
            let mut counts = vec![0usize; size];
            for codes in &self.codes {
                counts[codes[i] as usize] += 1;
            }
            let mut selected: Vec<_> = (1..size).collect();
            selected.sort_unstable_by_key(|&code| (std::cmp::Reverse(counts[code]), code));
            selected.truncate(if i == 0 { 64 } else { 160 });
            self.top[i] = selected.iter().map(|&code| code as u16).collect();
            let mut indices = vec![None; size];
            let mut values = json!({});
            // Keep each set of working bitmaps within 32 MiB.
            let bytes = total.div_ceil(8) + 12;
            for batch in selected.chunks((32 * 1024 * 1024 / bytes).max(1)) {
                let mut maps = vec![vec![0u8; bytes]; batch.len()];
                for (j, &code) in batch.iter().enumerate() {
                    indices[code] = Some(j);
                    maps[j][..4].copy_from_slice(b"RFBM");
                    maps[j][4..8].copy_from_slice(&1u32.to_le_bytes());
                    maps[j][8..12].copy_from_slice(&(total as u32).to_le_bytes());
                }
                for (doc, codes) in self.codes.iter().enumerate() {
                    if let Some(j) = indices[codes[i] as usize] {
                        maps[j][12 + (doc >> 3)] |= 1 << (doc & 7);
                    }
                }
                for (j, &code) in batch.iter().enumerate() {
                    indices[code] = None;
                    let p = packs.append(&maps[j])?;
                    values[code.to_string()] = json!({"count":counts[code],"packIndex":p.pack,"offset":p.start,"length":p.len,"physicalLength":p.len,"logicalLength":p.raw,"checksum":{"algorithm":"sha256","value":hex::encode(p.hash)}});
                }
            }
            if size > 1 {
                fields[name] = json!({"name":name,"kind":"facet","values":values});
            }
        }
        let table = packs.finish()?;
        for field in fields.as_object_mut().unwrap().values_mut() {
            for entry in field["values"].as_object_mut().unwrap().values_mut() {
                entry["pack"] = json!(table[entry["packIndex"].as_u64().unwrap() as usize]);
            }
        }
        let meta = json!({"format":"rffilterbitmap-v1","storage":"range-pack-v1","compression":"gzip-member","fields":fields,"packs":table});
        let (file, _, _) = object(dir, "filter-bitmaps/manifest", &serde_json::to_vec(&meta)?)?;
        manifest["lazy_manifests"]["filter_bitmaps"] = json!(file);
        manifest["features"]["filterBitmaps"] = json!(true);
        manifest["block_filters"] = json!(filters);
        Ok(())
    }
}

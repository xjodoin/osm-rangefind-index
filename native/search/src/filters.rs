//! Retain only two small facet codes per place. Multivalued type or category
//! rows use exact doc values. Detail postings include every distinct value.
use crate::binary::{object, Encode, Packs};
use anyhow::Result;
use roaring::RoaringBitmap;
use rustc_hash::FxHashMap;
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::Path, sync::OnceLock};
const FIELDS: [&str; 2] = ["category", "type"];

/// Canonical OSM POI types from `native/src/categories.json`, pinned into both
/// `filter_bitmaps` and `geo.category_cells` so high-frequency non-POI tags
/// cannot evict them.
pub fn canonical_type_names() -> &'static [String] {
    static NAMES: OnceLock<Vec<String>> = OnceLock::new();
    NAMES.get_or_init(|| {
        let spec: Value = serde_json::from_str(include_str!("../../src/categories.json"))
            .expect("valid categories.json");
        spec["types"]
            .as_array()
            .expect("categories.json types array")
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    })
}

fn select_top_codes(counts: &[usize], limit: usize, pinned: &[u16]) -> Vec<usize> {
    let mut is_pinned = vec![false; counts.len()];
    let mut pinned_present = Vec::new();
    for &raw in pinned {
        let code = raw as usize;
        if code >= 1 && code < counts.len() && counts[code] > 0 && !is_pinned[code] {
            is_pinned[code] = true;
            pinned_present.push(code);
        }
    }
    pinned_present.sort_unstable_by_key(|&code| (std::cmp::Reverse(counts[code]), code));
    let mut rest: Vec<usize> = (1..counts.len())
        .filter(|&code| counts[code] > 0 && !is_pinned[code])
        .collect();
    rest.sort_unstable_by_key(|&code| (std::cmp::Reverse(counts[code]), code));
    let keep = limit.max(pinned_present.len());
    let mut selected = pinned_present;
    selected.extend(rest);
    selected.truncate(keep);
    selected
}
// Keep a bounded posting list while building rarely tagged detail facets.
// Publish either every code for a field or none. Older readers may treat a
// partial group of matching codes as complete.
#[derive(Default)]
struct SparseFacet {
    rows: BTreeMap<u16, Vec<u32>>,
    count: usize,
}

impl SparseFacet {
    fn add(&mut self, code: u32, doc: u32) {
        if self.count >= 262_144 || !matches!(code, 1..=16) {
            self.rows.clear();
            self.count = usize::MAX;
            return;
        }
        self.rows.entry(code as u16).or_default().push(doc);
        self.count += 1;
    }
}

#[derive(Default)]
pub struct Filters {
    codes: Vec<[u16; 2]>,
    details: BTreeMap<&'static str, SparseFacet>,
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
    pub fn detail(&mut self, field: &'static str, codes: &[u32], doc: u32) {
        if !codes.is_empty()
            && matches!(
                field,
                "wheelchair"
                    | "toilets_wheelchair"
                    | "payment_contactless"
                    | "delivery"
                    | "takeaway"
                    | "drive_through"
                    | "outdoor_seating"
                    | "internet_access"
                    | "reservation"
                    | "fee"
            )
        {
            // Facet::add returns sorted, unique codes, exactly as encoded
            // in the fallback column. Never truncate to a single value.
            let postings = self.details.entry(field).or_default();
            for &code in codes {
                postings.add(code, doc);
            }
        }
    }
    pub fn detail_masks(&self, group: crate::access::Group) -> Option<FxHashMap<u32, [u16; 3]>> {
        // A scalar type code is stored alongside each tagged point.
        if !self.active[1] {
            return None;
        }
        let mut masks = FxHashMap::default();
        for (slot, name) in group.fields.iter().enumerate() {
            let Some(facet) = self.details.get(name) else {
                continue;
            };
            if facet.count == usize::MAX {
                return None;
            }
            for (&code, docs) in &facet.rows {
                for &doc in docs {
                    masks.entry(doc).or_insert([0; 3])[slot] |= 1 << (code - 1);
                    if masks.len() > crate::access::MAX_ROWS {
                        return None;
                    }
                }
            }
        }
        (!masks.is_empty()).then_some(masks)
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
    pub fn publish(
        &mut self,
        dir: &Path,
        manifest: &mut Value,
        adaptive: bool,
        roaring_v3: bool,
        pinned_types: &[u16],
    ) -> Result<()> {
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
            let selected = if i == 0 {
                select_top_codes(&counts, 64, &[])
            } else {
                select_top_codes(&counts, 256, pinned_types)
            };
            self.top[i] = selected.iter().map(|&code| code as u16).collect();
            let mut indices = vec![None; size];
            let mut values = json!({});
            if roaring_v3 {
                // Build Roaring bitmaps directly with zero dense byte allocation.
                let mut maps: Vec<RoaringBitmap> =
                    (0..selected.len()).map(|_| RoaringBitmap::new()).collect();
                for (j, &code) in selected.iter().enumerate() {
                    indices[code] = Some(j);
                }
                for (doc, codes) in self.codes.iter().enumerate() {
                    if let Some(j) = indices[codes[i] as usize] {
                        maps[j].insert(doc as u32);
                    }
                }
                for (j, &code) in selected.iter().enumerate() {
                    indices[code] = None;
                    let p = write_roaring_bitmap_v3(&mut packs, total as u32, &maps[j])?;
                    values[code.to_string()] = json!({"count":counts[code],"packIndex":p.pack,"offset":p.start,"length":p.len,"physicalLength":p.len,"logicalLength":p.raw,"checksum":{"algorithm":"sha256","value":hex::encode(p.hash)}});
                }
            } else {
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
                        let p = write_bitmap(&mut packs, &maps[j], adaptive)?;
                        values[code.to_string()] = json!({"count":counts[code],"packIndex":p.pack,"offset":p.start,"length":p.len,"physicalLength":p.len,"logicalLength":p.raw,"checksum":{"algorithm":"sha256","value":hex::encode(p.hash)}});
                    }
                }
            }
            if size > 1 {
                fields[name] = json!({"name":name,"kind":"facet","values":values});
            }
        }
        for (&name, facet) in &self.details {
            if facet.rows.is_empty() {
                continue;
            }
            let mut values = json!({});
            if roaring_v3 {
                let mut bitmap = RoaringBitmap::new();
                for (code, docs) in &facet.rows {
                    bitmap.clear();
                    for &doc in docs {
                        bitmap.insert(doc);
                    }
                    let p = write_roaring_bitmap_v3(&mut packs, total as u32, &bitmap)?;
                    values[code.to_string()] = json!({"count":docs.len(),"packIndex":p.pack,"offset":p.start,"length":p.len,"physicalLength":p.len,"logicalLength":p.raw,"checksum":{"algorithm":"sha256","value":hex::encode(p.hash)}});
                }
            } else {
                let mut map = vec![0u8; total.div_ceil(8) + 12];
                map[..4].copy_from_slice(b"RFBM");
                map[4..8].copy_from_slice(&1u32.to_le_bytes());
                map[8..12].copy_from_slice(&(total as u32).to_le_bytes());
                for (code, docs) in &facet.rows {
                    map[12..].fill(0);
                    for &doc in docs {
                        map[12 + (doc as usize >> 3)] |= 1 << (doc & 7);
                    }
                    let p = write_bitmap(&mut packs, &map, adaptive)?;
                    values[code.to_string()] = json!({"count":docs.len(),"packIndex":p.pack,"offset":p.start,"length":p.len,"physicalLength":p.len,"logicalLength":p.raw,"checksum":{"algorithm":"sha256","value":hex::encode(p.hash)}});
                }
            }
            fields[name] = json!({"name":name,"kind":"facet","values":values});
        }
        self.details.retain(|name, _| {
            crate::access::GROUPS
                .iter()
                .any(|g| g.fields.contains(name))
        });
        let table = packs.finish()?;
        for field in fields.as_object_mut().unwrap().values_mut() {
            for entry in field["values"].as_object_mut().unwrap().values_mut() {
                entry["pack"] = json!(table[entry["packIndex"].as_u64().unwrap() as usize]);
            }
        }
        let meta = json!({"format":"rffilterbitmap-v1","storage":"range-pack-v1","compression":"gzip-member","fields":fields,"packs":table});
        let (file, _, _) = object(dir, "filter-bitmaps/manifest", &serde_json::to_vec(&meta)?)?;
        manifest["lazy_manifests"]["filter_bitmaps"] = json!(file);
        if roaring_v3 {
            manifest["features"]["roaringBitmapsV3"] = json!(true);
        } else if adaptive {
            manifest["features"]["adaptiveBitmapsV2"] = json!(true);
        }
        manifest["features"]["filterBitmaps"] = json!(true);
        manifest["block_filters"] = json!(filters);
        Ok(())
    }
}

#[test]
fn detail_postings_fail_closed_when_a_code_exceeds_the_limit() {
    let mut facet = SparseFacet::default();
    facet.add(1, 10);
    facet.add(2, 10);
    assert_eq!(facet.rows.len(), 2);
    facet.add(17, 11);
    facet.add(1, 12);
    assert!(facet.rows.is_empty());
}

#[test]
fn access_masks_are_complete_or_omitted() {
    let mut f = Filters::new();
    f.add([Some(1), Some(7)]);
    f.detail("wheelchair", &[1, 3], 0);
    f.detail("toilets_wheelchair", &[16], 0);
    f.detail("payment_contactless", &[2], 0);
    assert_eq!(
        f.detail_masks(crate::access::GROUPS[0]).unwrap()[&0],
        [5, 32768, 2]
    );
    f.detail("delivery", &[1, 2], 0);
    f.detail("wheelchair", &[17], 0);
    assert_eq!(
        f.detail_masks(crate::access::GROUPS[1]).unwrap()[&0],
        [3, 0, 0]
    );
    assert!(f.detail_masks(crate::access::GROUPS[0]).is_none());
    let mut f = Filters::new();
    f.add([Some(1), None]);
    f.detail("wheelchair", &[1], 0);
    assert!(f.detail_masks(crate::access::GROUPS[0]).is_none());
}

#[test]
fn canonical_types_are_pinned_in_select_top_codes() {
    let names = canonical_type_names();
    for expected in [
        "hospital",
        "restaurant",
        "cafe",
        "pharmacy",
        "museum",
        "university",
        "aerodrome",
        "hotel",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "missing canonical type {expected}"
        );
    }

    let mut counts = vec![0usize; 260];
    for code in 1..=220 {
        counts[code] = 1000 + code;
    }
    counts[250] = 5; // rare pinned type
    counts[251] = 0; // absent pinned type
    counts[240] = 10; // rare unpinned type (should be kept after 220 + 1)

    let selected = select_top_codes(&counts, 256, &[250, 251, 250, 9999]);
    assert!(selected.contains(&250), "rare pinned code 250 must be included");
    assert!(!selected.contains(&251), "zero-count pinned code 251 must be excluded");
    assert!(selected.contains(&220), "top frequent code must be included");
    assert!(selected.contains(&240), "remaining room should keep code 240");
    assert!(selected.len() <= 256);

    // When limit is smaller than non-pinned high-frequency codes, pinned wins.
    let tight = select_top_codes(&counts, 5, &[250, 251]);
    assert_eq!(tight, vec![250, 220, 219, 218, 217]);
}

fn write_roaring_bitmap_v3(
    packs: &mut Packs,
    total: u32,
    bitmap: &RoaringBitmap,
) -> Result<crate::binary::Ptr> {
    let mut out = Vec::with_capacity(12 + bitmap.serialized_size());
    out.extend_from_slice(b"RFBM");
    out.extend_from_slice(&3u32.to_le_bytes());
    out.extend_from_slice(&total.to_le_bytes());
    bitmap.serialize_into(&mut out)?;
    packs.append(&out)
}

/// Independent decisions keep dense bitsets as-is. For sparse sets store
/// gap-coded nonzero bytes. The reader expands once into the same hot cache.
fn write_bitmap(packs: &mut Packs, raw: &[u8], adaptive: bool) -> Result<crate::binary::Ptr> {
    if !adaptive || raw.len() < 76 || raw.len() - 12 > 32 * 1024 * 1024 {
        return packs.append(raw);
    }
    let mut sparse = raw[..12].to_vec();
    sparse[4] = 2;
    let mut next = 0;
    for (index, &v) in raw[12..].iter().enumerate() {
        if v != 0 {
            sparse.var(index - next);
            sparse.push(v);
            next = index + 1;
            if sparse.len() >= raw.len() {
                return packs.append(raw);
            }
        }
    }
    let dense = crate::binary::compressed(raw);
    let candidate = crate::binary::compressed(&sparse);
    if candidate.len() < dense.len() {
        packs.append_compressed(&candidate, sparse.len())
    } else {
        packs.append_compressed(&dense, raw.len())
    }
}

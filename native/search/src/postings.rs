//! Sorted reducers. A term gets one posting list per shard. Small lists live
//! in the directory member. Large lists spill independently verifiable blocks.
use crate::{
    binary::{front, object, Directory, Encode, Packs},
    filters::Filters,
    runs::Runs,
    scoring::Scoring,
};
use anyhow::Result;
use flate2::{write::GzEncoder, Compression};
use rayon::prelude::*;
use serde_json::{json, Value};
use std::{
    fs::File,
    io::{BufWriter, Write},
    path::Path,
};

mod adaptive;

const BASE: usize = 3;
const MAX: usize = 10;
const TARGET: usize = 192 * 1024;
const BLOCK: usize = 256;
fn prefix(s: &str, depth: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        if units >= depth {
            return &s[..i];
        }
        units += c.len_utf16();
    }
    s
}

struct Record {
    key: String,
    header: Vec<u8>,
    data: Vec<u8>,
    rank: usize,
    count: usize,
    partition_bytes: usize,
}
// Typo lookup probes a bounded number of prefix buckets. The contents of
// each bucket must remain identical regardless of the physical block codec
// or pack boundaries. Account for the original pair-varint representation
// and its fixed-size packs without allocating or writing a second stream.
#[derive(Default)]
struct Partition {
    ordinal: usize,
    used: usize,
}
fn width(n: usize) -> usize {
    (usize::BITS - n.leading_zeros()).max(1).div_ceil(7) as usize
}
impl Partition {
    fn advance(&mut self, len: usize, raw: usize) -> usize {
        if self.used + len > crate::binary::DEFAULT_PACK_LIMIT {
            self.ordinal += 1;
            self.used = 0;
        }
        let size = width(self.ordinal) + width(self.used) + width(len) + width(raw);
        self.used += len;
        size
    }
}
impl Record {
    fn term(
        key: String,
        rows: &[(u32, u32)],
        idf: f64,
        packs: &mut Packs,
        filters: &Filters,
        adaptive: bool,
        layout: &mut Partition,
    ) -> Result<Self> {
        let mut data = vec![];
        let mut header = vec![];
        let external = rows.len() > 2048;
        let mut impacts = Vec::new();
        let (mut original, mut actual, mut raw_offset) = (0, 0, 0);
        let mut offset = 0;
        header.seq(&[BLOCK, rows.len().div_ceil(BLOCK), external as usize]);
        if external {
            let chunks: Vec<&[(u32, u32)]> = rows.chunks(BLOCK).collect();
            let prepared: Vec<_> = chunks
                .into_par_iter()
                .map(|group| {
                    let mut impacts = Vec::new();
                    let mut bytes = Vec::with_capacity(6 * group.len());
                    let (mut max, mut best) = (0, 0);
                    for &(doc, score) in group {
                        let impact = ((score as f64 * idf / 10.).round() as usize).max(1);
                        bytes.seq(&[doc as usize, impact]);
                        if adaptive {
                            impacts.push((doc, impact));
                        }
                        if impact > max {
                            max = impact;
                            best = doc as usize;
                        }
                    }
                    let orig_raw_len = bytes.len();
                    let mut gzip = crate::binary::compressed(&bytes);
                    let orig_gz_len = gzip.len();
                    let codec = adaptive::select(&impacts, &mut bytes, Some(&mut gzip));
                    let mut summary_bytes = Vec::new();
                    filters.summary(group.iter().map(|r| r.0), &mut summary_bytes);
                    (
                        orig_raw_len,
                        orig_gz_len,
                        bytes.len(),
                        gzip,
                        codec,
                        group.len(),
                        max,
                        best,
                        group[0].0 as usize,
                        group.last().unwrap().0 as usize,
                        summary_bytes,
                    )
                })
                .collect();
            for (
                orig_raw_len,
                orig_gz_len,
                final_raw_len,
                gzip,
                codec,
                group_len,
                max,
                best,
                first_doc,
                last_doc,
                summary_bytes,
            ) in prepared
            {
                original += width(raw_offset);
                actual += width(offset);
                raw_offset += orig_raw_len;
                original += layout.advance(orig_gz_len, orig_raw_len);
                header.seq(&[offset, group_len, max, best, first_doc, last_doc, codec]);
                header.extend_from_slice(&summary_bytes);
                offset += final_raw_len;
                let ptr = packs.append_compressed(&gzip, final_raw_len)?;
                actual += width(ptr.pack) + width(ptr.start) + width(ptr.len) + width(ptr.raw);
                ptr.encode(&mut header, false);
                header.var(0);
            }
        } else {
            for group in rows.chunks(BLOCK) {
                impacts.clear();
                let mut bytes = Vec::with_capacity(6 * group.len());
                let (mut max, mut best) = (0, 0);
                for &(doc, score) in group {
                    let impact = ((score as f64 * idf / 10.).round() as usize).max(1);
                    bytes.seq(&[doc as usize, impact]);
                    if adaptive {
                        impacts.push((doc, impact));
                    }
                    if impact > max {
                        max = impact;
                        best = doc as usize;
                    }
                }
                original += width(raw_offset);
                actual += width(offset);
                raw_offset += bytes.len();
                original += bytes.len();
                let codec = adaptive::select(&impacts, &mut bytes, None);
                header.seq(&[
                    offset,
                    group.len(),
                    max,
                    best,
                    group[0].0 as usize,
                    group.last().unwrap().0 as usize,
                    codec,
                ]);
                filters.summary(group.iter().map(|r| r.0), &mut header);
                offset += bytes.len();
                actual += bytes.len();
                data.append(&mut bytes);
                header.var(0);
            }
        }
        header.seq(&[0, 0, 0]);
        Ok(Self {
            partition_bytes: header.len() + data.len() + original - actual,
            key,
            header,
            data,
            rank: 0,
            count: rows.len(),
        })
    }
    fn authority(key: String, n: usize, best: &[(u32, u32)]) -> Self {
        let mut header = vec![];
        let mut rank = 0;
        header.var(n);
        if let Some(s) = rangefind::authority::parse_autocomplete_key(&key) {
            let weight = if best[0].1 == 0 {
                n
            } else {
                best[0].1 as usize
            };
            header.var(weight);
            rank = weight * 2
                + usize::from(rangefind::authority::autocomplete_full(
                    &s.display,
                    &s.normalized,
                ));
        }
        header.var(best.len());
        for &(doc, weight) in best {
            header.seq(&[doc as usize, weight as usize]);
        }
        Self {
            partition_bytes: header.len(),
            key,
            header,
            data: vec![],
            rank,
            count: n,
        }
    }
}

struct Buckets {
    directory: Directory,
    authority: bool,
    records: Vec<Record>,
    bytes: usize,
    depth: usize,
    splits: Vec<String>,
    lexicon: Vec<u8>,
    lexicon_shards: usize,
}
impl Buckets {
    fn new(dir: &Path, authority: bool, content_defined: bool) -> Result<Self> {
        let path = dir.join(if authority { "authority" } else { "terms" });
        Ok(Self {
            directory: Directory::new(path)?.content_defined(content_defined),
            authority,
            records: vec![],
            bytes: 0,
            depth: BASE,
            splits: vec![],
            lexicon: vec![],
            lexicon_shards: 0,
        })
    }
    fn add(&mut self, record: Record) -> Result<()> {
        if let Some(prev) = self.records.last() {
            if prefix(&prev.key, self.depth) != prefix(&record.key, self.depth) {
                self.flush()?;
            }
        }
        while self
            .splits
            .last()
            .is_some_and(|k| !record.key.starts_with(k))
        {
            self.splits.pop();
        }
        self.depth = BASE + self.splits.len();
        self.bytes += record.key.len() + record.partition_bytes + 16;
        self.records.push(record);
        if self.bytes > TARGET && self.depth < MAX && self.records.len() > 1 {
            self.splits
                .push(prefix(&self.records[0].key, self.depth).into());
            let records = std::mem::take(&mut self.records);
            self.bytes = 0;
            for r in records {
                self.add(r)?;
            }
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        if self.records.is_empty() {
            return Ok(());
        }
        let key = prefix(&self.records[0].key, self.depth).to_string();
        let mut bytes = if self.authority {
            b"RFAU".to_vec()
        } else {
            b"RFPS".to_vec()
        };
        bytes.seq(&[if self.authority { 4 } else { 6 }, self.records.len()]);
        if self.authority && key.starts_with("s|") {
            self.lexicon.var(0);
            self.lexicon.text(&key);
            self.lexicon
                .var(self.records.iter().map(|r| r.rank).max().unwrap());
            self.lexicon.var(self.records.len());
            self.lexicon_shards += 1;
        }
        let mut offset = 0;
        let mut previous = "";
        for r in &self.records {
            if self.authority {
                front(&mut bytes, previous, &r.key);
                previous = &r.key;
            } else {
                bytes.text(&r.key);
                bytes.seq(&[r.count, r.count, offset, r.data.len()]);
                offset += r.data.len();
            }
            bytes.extend(&r.header);
        }
        for r in self.records.drain(..) {
            bytes.extend(r.data);
        }
        self.directory.insert(&key, &bytes)?;
        self.bytes = 0;
        Ok(())
    }
}

pub fn terms(
    dir: &Path,
    runs: Runs,
    mut scoring: Scoring,
    filters: &Filters,
    manifest: &mut Value,
    content_defined: bool,
) -> Result<()> {
    let mut layout = Partition::default();
    let mut blocks = Packs::new(dir.join("terms/block-packs"))?.content_defined(content_defined);
    let mut vocab = GzEncoder::new(
        BufWriter::new(File::create(dir.join("_build/terms.jsonl.gz"))?),
        Compression::fast(),
    );
    let mut buckets = Buckets::new(dir, false, content_defined)?;
    let mut current = String::new();
    let mut rows = vec![];
    let (mut terms, mut postings) = (0usize, 0usize);
    let mut emit = |term: String, rows: &[(u32, u32)]| -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        serde_json::to_writer(&mut vocab, &term)?;
        vocab.write_all(b"\n")?;
        let idf = scoring.idf(&term, rows.len())?;
        let entry = Record::term(
            term,
            rows,
            idf,
            &mut blocks,
            filters,
            manifest["features"]["adaptivePostings"] == true,
            &mut layout,
        )?;
        buckets.add(entry)?;
        terms += 1;
        postings += rows.len();
        Ok(())
    };
    runs.drain(|key, doc, score| {
        if key != current {
            emit(std::mem::replace(&mut current, key), &rows)?;
            rows.clear();
        }
        rows.push((doc, score));
        Ok(())
    })?;
    emit(current, &rows)?;
    buckets.flush()?;
    let table = blocks.finish()?;
    manifest["features"]["externalPostingBlocks"] = json!(!table.is_empty());
    manifest["object_store"]["pack_table"]["postingBlocks"] = json!(table);
    manifest["stats"] =
        json!({"terms":terms,"postings":postings,"base_shard_depth":BASE,"max_shard_depth":MAX});
    manifest["directory"] = buckets.directory.finish()?;
    vocab.finish()?.flush()?;
    Ok(())
}

pub fn authority(
    dir: &Path,
    runs: Runs,
    manifest: &mut Value,
    compact: bool,
    content_defined: bool,
) -> Result<()> {
    let mut buckets = Buckets::new(dir, true, content_defined)?;
    let mut sidecar = crate::sidecar::Writer::create(&dir.join("_build"), compact)?;
    let mut current = String::new();
    let mut best = vec![];
    let mut count = 0;
    let (mut keys, mut suggestions, mut rows) = (0usize, 0usize, 0usize);
    let mut emit = |key: String, n: usize, best: &[(u32, u32)]| -> Result<()> {
        if n == 0 {
            return Ok(());
        }
        if key.starts_with("s|") {
            sidecar.push(
                &key,
                if best[0].1 == 0 {
                    n as u64
                } else {
                    u64::from(best[0].1)
                },
                n as u64,
                u64::from(best[0].0) + 1,
            )?;
            suggestions += 1;
            rows += n;
        }
        buckets.add(Record::authority(key, n, best))?;
        keys += 1;
        Ok(())
    };
    runs.drain(|key, doc, score| {
        if current != key {
            emit(std::mem::replace(&mut current, key), count, &best)?;
            count = 0;
            best.clear();
        }
        count += 1;
        let limit = if current.starts_with("s|") { 3 } else { 64 };
        let i = best.partition_point(|&(_, s)| s >= score);
        if i < limit {
            best.insert(i, (doc, score));
            best.truncate(limit);
        }
        Ok(())
    })?;
    emit(current, count, &best)?;
    sidecar.finish()?;
    buckets.flush()?;
    let mut lexicon = b"RFLX".to_vec();
    lexicon.seq(&[1, 1, buckets.lexicon_shards]);
    lexicon.append(&mut buckets.lexicon);
    lexicon.var(0);
    let (file, _, bytes) = object(dir, "authority/lexicon-root", &lexicon)?;
    let directory = buckets.directory.finish()?;
    let fields:Vec<_>=[("address","address",4000000),("address_interpolation","interpolation_keys",3000000),("postcode","postal_lookup",5000000),("street","street_authority",2000000)].into_iter().map(|(name,path,w)|{
        json!({"name":name,"path":path,"weight":w,"surfaceWeight":2*w,"exactWeight":w,"tokenWeight":w*8/10,"surface":name=="street","exact":name=="street"||name=="address_interpolation","tokens":false,"normalizer":if name=="address_interpolation"{"address-range"}else{"address"}})
    }).collect();
    manifest["authority"] = json!({"format":"rfauth-v2","storage":"range-pack-v1","compression":"gzip-member","fields":fields,
    "base_shard_depth":BASE,"max_shard_depth":MAX,"keys":keys,"packs":directory["pack_table"].as_array().unwrap().len(),"directory":directory,
    "autocomplete":{"format":"rflexicon-v1","fields":[{"path":"search_name","weightPath":"population","tokenPrefixes":true,"maxTokenKeys":4,"minKeyLength":1},{"path":"aliases","weightPath":"population","tokenPrefixes":true,"maxTokenKeys":4,"minKeyLength":1}],
        "max_doc_rows":3,"keys":suggestions,"rows":rows,"shards":buckets.lexicon_shards,"hot_prefixes":0,
        "directory":{"file":file,"bytes":bytes,"logical_bytes":lexicon.len(),"immutable":true}
    }});
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    // Even a single additional prefix split can change which typo
    // completions fit the reader's lookup budget. Exercise both inline
    // and external entries and multi-byte stream offsets.
    #[test]
    fn codec_changes_do_not_repartition_the_dictionary() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut fixed = Packs::new(root.path().join("old"))?;
        let mut cdc = Packs::new(root.path().join("new"))?.content_defined(true);
        let mut plain = Partition::default();
        let mut adaptive = Partition::default();
        let mut filters = Filters::new();
        let rows: Vec<_> = (0..131072u32)
            .map(|i| {
                filters.add([None, None]);
                (i, 20 + (i / 23) % 5)
            })
            .collect();
        let mut reduced = false;
        for size in [1, 9, 256, 257, 1450, 2048, 2049, 131072, 4200] {
            let docs = &rows[..size];
            let old = Record::term(
                "star".into(),
                docs,
                4.2,
                &mut fixed,
                &filters,
                false,
                &mut plain,
            )?;
            let new = Record::term(
                "star".into(),
                docs,
                4.2,
                &mut cdc,
                &filters,
                true,
                &mut adaptive,
            )?;
            assert_eq!(old.partition_bytes, old.header.len() + old.data.len());
            assert_eq!(new.partition_bytes, old.partition_bytes);
            reduced |= new.data.len() < old.data.len();
        }
        assert!(reduced);
        Ok(())
    }
}

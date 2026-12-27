//! Streaming federation. The largest heap contains one head per regional
//! sidecar. Compare in UTF-16 order to match Rangefind's browser reader.
use anyhow::{ensure, Context, Result};
use rf_search::binary::{object, Directory, Encode, Packs};
use rf_search::sidecar::Rows as Source;
use serde_json::{json, Value};
use std::fs::File;
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BinaryHeap},
    path::{Path, PathBuf},
};

#[derive(Eq, PartialEq)]
struct Head {
    key: String,
    source: usize,
    row: Value,
}
impl Ord for Head {
    fn cmp(&self, b: &Self) -> Ordering {
        let cmp = if b.key.is_ascii() || self.key.is_ascii() {
            b.key.cmp(&self.key)
        } else {
            b.key.encode_utf16().cmp(self.key.encode_utf16())
        };
        cmp.then_with(|| b.source.cmp(&self.source))
    }
}
impl PartialOrd for Head {
    fn partial_cmp(&self, b: &Self) -> Option<Ordering> {
        Some(self.cmp(b))
    }
}
fn advance(source: usize, input: &mut Source, heap: &mut BinaryHeap<Head>) -> Result<()> {
    if let Some(row) = input.advance()? {
        let key = row
            .as_str()
            .or_else(|| row[0].as_str())
            .context("invalid routing sidecar")?
            .to_owned();
        heap.push(Head { key, source, row });
    }
    Ok(())
}
fn merge(
    paths: &[PathBuf],
    file: &str,
    mut visit: impl FnMut(String, &[(usize, Value)]) -> Result<()>,
) -> Result<usize> {
    let mut sources = Vec::new();
    let mut heap = BinaryHeap::new();
    for (i, path) in paths.iter().enumerate() {
        let mut stream = Source::open(&path.join("_build"), file)?;
        advance(i, &mut stream, &mut heap)?;
        sources.push(stream);
    }
    let mut rows = vec![];
    let mut count = 0;
    while let Some(head) = heap.pop() {
        if count % 8192 == 0 {
            crate::running()?
        }
        let key = head.key;
        rows.clear();
        rows.push((head.source, head.row));
        advance(head.source, &mut sources[head.source], &mut heap)?;
        while heap.peek().is_some_and(|h| h.key == key) {
            let h = heap.pop().unwrap();
            ensure!(
                rows.last().unwrap().0 < h.source,
                "duplicate or unsorted key in {file}"
            );
            rows.push((h.source, h.row));
            advance(h.source, &mut sources[h.source], &mut heap)?;
        }
        visit(key, &rows)?;
        count += 1;
    }
    Ok(count)
}
#[derive(Default)]
struct Batch {
    first: String,
    last: String,
    bytes: Vec<u8>,
    count: usize,
}
impl Batch {
    fn add(&mut self, key: &str) {
        if self.count == 0 {
            self.first = key.to_string();
        }
        rf_search::binary::front(&mut self.bytes, &self.last, key);
        self.last.clear();
        self.last.push_str(key);
        self.count += 1;
    }
    fn finish(&mut self, magic: &[u8], version: usize) -> Vec<u8> {
        let mut result = magic.to_vec();
        result.seq(&[version, self.count]);
        result.append(&mut self.bytes);
        self.count = 0;
        self.last.clear();
        result
    }
    fn segment(&mut self, dir: &mut Directory, magic: &[u8]) -> Result<()> {
        if self.count > 0 {
            let buf = self.finish(magic, 1);
            dir.insert(&self.first, &buf)?;
        }
        Ok(())
    }
}
pub fn text(base: &Path, paths: &[PathBuf], ids: &[String], analysis: &Value) -> Result<Value> {
    let mut dir = Directory::new(base.join("text-routing"))?;
    let mut batch = Batch::default();
    let count = merge(paths, "terms.jsonl.gz", |key, rows| {
        batch.add(&key);
        batch.bytes.var(rows.len());
        let mut next = 0;
        for &(idx, _) in rows {
            batch.bytes.var(idx - next);
            next = idx + 1;
        }
        if batch.count >= 4096 {
            batch.segment(&mut dir, b"RFTR")?
        }
        Ok(())
    })?;
    batch.segment(&mut dir, b"RFTR")?;
    ensure!(count > 0, "empty text routing directory");
    Ok(
        json!({"format":"rftextroute-v1","version":1,"term_count":count,"shard_ids":ids,"suggest_prefix":false,"analysis":analysis,"directory":dir.finish()?}),
    )
}
fn prefix(key: &str, depth: usize) -> &str {
    let mut units = 0;
    for (i, c) in key.char_indices() {
        if units >= depth {
            return &key[..i];
        }
        units += c.len_utf16();
    }
    key
}
mod prefix;
struct Suggest {
    fst: Option<prefix::PrefixIndex>,
    packs: Packs,
    segments: Directory,
    shard: String,
    entries: Batch,
    index: Batch,
    max_rank: usize,
    rows: usize,
    shards: usize,
}
impl Suggest {
    fn flush(&mut self) -> Result<()> {
        if self.entries.count == 0 {
            return Ok(());
        }
        let count = self.entries.count;
        let ptr = self.packs.append(&self.entries.finish(b"RFAU", 5))?;
        if let Some(fst) = &mut self.fst {
            fst.page(ptr, self.max_rank, count);
            if fst.full() {
                fst.finish(&mut self.segments)?;
            }
        } else {
            self.index.add(&self.shard);
            self.index.bytes.seq(&[self.max_rank, count]);
            ptr.encode(&mut self.index.bytes, false);
        }
        self.shards += 1;
        self.max_rank = 0;
        if self.index.count >= 512 {
            self.index.segment(&mut self.segments, b"RFLP")?;
        }
        Ok(())
    }
    fn add(&mut self, key: &str, rows: &[(usize, Value)]) -> Result<()> {
        let shard = prefix(key, 10);
        if self.shard != shard {
            // Never split an existing ten-unit prefix across two pages.
            // Join only adjacent small buckets to cap sparse-query overfetch.
            if self.fst.as_ref().is_none_or(|fst| fst.full())
                || self.entries.count >= 32
                || self.entries.bytes.len() >= 2048
            {
                self.flush()?;
            }
            if let Some(fst) = &mut self.fst {
                fst.add(shard, self.entries.count == 0);
            }
            self.shard = shard.to_string();
        }
        self.entries.add(key);
        let mut sorted = vec![];
        let mut count = 0;
        for &(i, ref row) in rows {
            let weight = row[1].as_u64().context("missing suggestion weight")? as usize;
            count += row[2].as_u64().context("missing suggestion count")? as usize;
            sorted.push((i, weight, row[3].as_u64().unwrap_or_default() as usize));
        }
        sorted.sort_by_key(|r| (std::cmp::Reverse(r.1), r.0));
        let (ordinal, weight, doc) = sorted[0];
        let weight = if weight == 0 { rows.len() } else { weight };
        self.max_rank = self
            .max_rank
            .max(weight.saturating_mul(2).saturating_add(1));
        let total = count.max(rows.len());
        self.rows += total;
        let b = &mut self.entries.bytes;
        b.seq(&[total, weight, rows.len().min(16)]);
        for &(i, score, _) in sorted.iter().take(16) {
            b.seq(&[i, score]);
        }
        if doc > 0 && sorted.get(1).is_none_or(|r| r.1 != sorted[0].1) {
            b.seq(&[ordinal + 1, doc - 1]);
        } else {
            b.var(0)
        }
        Ok(())
    }
}
pub fn suggest(
    base: &Path,
    paths: &[PathBuf],
    ids: &[String],
    compact: bool,
) -> Result<Option<Value>> {
    let auth = base.join("authority");
    let mut writer = Suggest {
        fst: compact.then(prefix::PrefixIndex::default),
        packs: Packs::new(auth.join("packs"))?,
        segments: Directory::new(auth.join("lexicon-directory"))?,
        shard: String::new(),
        entries: Batch::default(),
        index: Batch::default(),
        rows: 0,
        max_rank: 0,
        shards: 0,
    };
    let keys = merge(paths, "suggest.jsonl.gz", |k, rows| writer.add(&k, rows))?;
    if keys == 0 {
        return Ok(None);
    }
    writer.flush()?;
    if let Some(fst) = &mut writer.fst {
        fst.finish(&mut writer.segments)?;
    }
    writer.index.segment(&mut writer.segments, b"RFLP")?;
    let mut dir = writer.segments.finish()?;
    for field in ["root", "pages"] {
        dir[field] = json!(format!("authority/{}", dir[field].as_str().unwrap()));
    }
    let packs = writer.packs.finish()?;
    let raw = b"RFLX\x01\x01\x00\x00";
    let (file, _, bytes) = object(&auth, "lexicon-root", raw)?;
    let rows = writer.rows;
    let shards = writer.shards;
    let pack_bytes = packs
        .iter()
        .map(|s| auth.join("packs").join(s).metadata().map(|m| m.len()))
        .sum::<std::io::Result<u64>>()?;
    let mut auto = json!({"format":"rflexicon-v2","weighted":true,"keys":keys,"rows":rows,"shards":shards,
  "root":{"file":format!("authority/{file}"),"bytes":bytes,"logical_bytes":raw.len(),"immutable":true},
  "segments":{"entries":shards,"count":dir["entries"],"segment_shards":512,"directory":dir,"pack_dir":"authority/lexicon-directory/packs/","packs":dir["pack_table"]},
  "authority_packs":packs.len(),"hot_prefixes":0,"hot_list_size":0,"hot_bytes":0});
    if compact {
        auto["segments"]["encoding"] = json!("rf-prefix-fst-v2");
    }
    Ok(Some(
        json!({"format":"rfsuggestroute-v2","version":2,"weighted":true,"shard_ids":ids,"keys":keys,"rows":rows,
 "authority":{"storage":"range-pack-v1","compression":"gzip-member","format":"rfauth-v2","fields":[],"max_rows_per_key":16,"base_shard_depth":10,"max_shard_depth":10,"target_shard_rows":4096,"keys":keys,"rows":rows,"shards":shards,"autocomplete":auto,"packs":packs,"pack_bytes":pack_bytes}}),
    ))
}

pub fn categories(paths: &[PathBuf]) -> Result<Value> {
    let spec: Value = serde_json::from_str(include_str!("categories.json"))?;
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for path in paths {
        let data: Vec<Value> =
            serde_json::from_reader(File::open(path.join("_build/types.json"))?)?;
        for row in data {
            let key = row["value"].as_str().context("missing category")?;
            *counts.entry(key.to_string()).or_default() += row["n"].as_u64().unwrap_or(0);
        }
    }
    let mut types = vec![];
    let mut aliases = json!({});
    for (key, n) in counts {
        let folded = crate::documents::identity(&key);
        if spec["excluded"].as_array().unwrap().contains(&json!(key))
            || folded.encode_utf16().count() > 32
            || folded.split_whitespace().count() > 3
            || !folded.chars().any(char::is_alphabetic)
        {
            continue;
        }
        if n >= 250
            || spec["types"].as_array().unwrap().contains(&json!(key))
            || spec["aliases"][&key].is_array()
        {
            types.push(key);
        }
    }
    for (key, names) in spec["aliases"].as_object().unwrap() {
        if !types.contains(key) {
            continue;
        }
        for name in names.as_array().unwrap() {
            let k = name.as_str().unwrap();
            if aliases[k].is_null() {
                aliases[k] = json!(key)
            }
        }
    }
    Ok(json!({"version":1,"facet":"type","types":types,"aliases":aliases}))
}

//! Private, one-generation memoization of exact contractions and gzip members.
//!
//! Only the directed graph seen by Dijkstra matters. The outside world's
//! influence is the set of boundary vertices, which is computed afresh from
//! both ends of every edge. Coordinates, road names and geometry are encoded
//! separately. Every ancestor still consumes freshly assembled child arcs,
//! including cross-cell links. A changed child can invalidate any ancestor.
use super::{Arc, Cell, Limit, Table};
use crate::{encode::Binary, source::Cursor};
use anyhow::{ensure, Context, Result};
use libdeflater::{CompressionLvl, Compressor, Decompressor};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{Read, Write},
    ops::Range,
    path::{Path, PathBuf},
};

/// The three profiles together retain at most 24 MiB per region.
pub const PARTITION_BYTES_PER_PROFILE: u64 = 8 * 1024 * 1024;

// Bump if path ordering, witness semantics or the cache encoding changes.
const MAGIC: &[u8; 8] = b"RFSHORT2";
const MAX_CELL_BYTES: usize = 4 << 20;
// An unused bit in the private entry's inflated length. Old entries
// remain readable, and old versions safely reject these as oversized.
const DELTA_WEIGHTS: u32 = 1 << 31;
const MAX_PREDICTORS: usize = 65536;
type Key = [u8; 32];

#[derive(Clone, Copy, Default, Debug)]
pub struct PartitionStats {
    pub reused: usize,
    pub rebuilt: usize,
    pub gzip_reused: usize,
    pub bytes: u64,
}

#[derive(Default)]
struct Previous {
    bytes: Vec<u8>,
    index: HashMap<Key, Range<usize>>,
}

impl Previous {
    fn load(path: &Path, budget: usize) -> Result<Self> {
        let metadata = fs::symlink_metadata(path)?;
        ensure!(
            metadata.is_file() && metadata.len() <= budget as u64,
            "Invalid shortcut cache file"
        );
        let mut bytes = Vec::new();
        File::open(path)?
            .take(budget as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= budget && bytes.starts_with(MAGIC) && bytes.len() >= MAGIC.len() + 32,
            "Unknown shortcut cache"
        );
        let end = bytes.len() - 32;
        ensure!(
            Sha256::digest(&bytes[..end])[..] == bytes[end..],
            "Damaged shortcut cache"
        );
        let mut index = HashMap::new();
        let mut p = MAGIC.len();
        while p < end {
            let key = bytes
                .get(p..p + 32)
                .context("Missing shortcut cache key")?
                .try_into()?;
            p += 32;
            let size = u32::from_le_bytes(
                bytes
                    .get(p..p + 4)
                    .context("Missing shortcut cache size")?
                    .try_into()?,
            ) as usize;
            p += 4;
            ensure!(
                size <= end.saturating_sub(p) && size >= 4,
                "Invalid shortcut cache entry"
            );
            index.insert(key, p..p + size);
            p += size;
        }
        Ok(Self { bytes, index })
    }
}

// Prioritize repeated shortest-path work saved per retained byte instead
// of keeping the first few geographic cells and starving later partitions.
// The priority affects eviction only. A miss always runs a full contraction.
#[derive(Default)]
struct Retained {
    entries: BTreeMap<(u64, Key), Vec<u8>>,
    bytes: usize,
}
impl Retained {
    fn insert(&mut self, key: Key, cell: &Cell, entry: &[u8], budget: usize) {
        let work = (cell.arcs.len() as u64)
            .saturating_mul(cell.border.len() as u64)
            .saturating_mul(cell.globals.len().ilog2() as u64 + 1);
        self.retain(key, entry, budget, work.max(1));
    }
    fn retain(&mut self, key: Key, entry: &[u8], budget: usize, work: u64) {
        let cost = entry.len() + 36;
        let capacity = budget - MAGIC.len() - 32;
        if cost > capacity {
            return;
        }
        let priority = (
            (work.saturating_mul(1024) / cost as u64).max(u64::from(work > 0)),
            key,
        );
        if self.entries.contains_key(&priority) {
            return;
        }
        if self.bytes + cost > capacity
            && self
                .entries
                .first_key_value()
                .is_some_and(|(k, _)| *k >= priority)
        {
            return;
        }
        self.entries.insert(priority, entry.to_vec());
        self.bytes += cost;
        while self.bytes > capacity {
            let (_, v) = self.entries.pop_first().expect("positive cache occupancy");
            self.bytes -= v.len() + 36;
        }
    }
    fn bytes(&mut self) -> Vec<u8> {
        let mut next = Vec::with_capacity(MAGIC.len() + self.bytes + 32);
        next.extend(MAGIC);
        for ((_, key), blob) in std::mem::take(&mut self.entries) {
            next.extend(key);
            next.extend((blob.len() as u32).to_le_bytes());
            next.extend(blob);
        }
        next.extend(Sha256::digest(&next));
        next
    }
}

pub(crate) struct PartitionCache {
    path: PathBuf,
    budget: usize,
    old: Previous,
    next: Retained,
    encoder: Compressor,
    decoder: Decompressor,
    stats: PartitionStats,
}

impl PartitionCache {
    pub(crate) fn open(dir: &Path, mode: &str, pbf_bytes: u64) -> Self {
        let budget = (pbf_bytes / 8).clamp(128 * 1024, PARTITION_BYTES_PER_PROFILE) as usize;
        let path = dir.join(format!("road-shortcuts-{mode}.cache"));
        // This directory is private to one region under the indexer's
        // exclusive lock. Bound leftovers from a killed worker to one
        // known staging filename per profile.
        let pending = path.with_extension("partial");
        if pending.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
            let _ = fs::remove_file(pending);
        }
        let old = Previous::load(&path, budget).unwrap_or_default();
        Self {
            path,
            budget,
            old,
            next: Retained::default(),
            encoder: Compressor::new(CompressionLvl::new(1).unwrap()),
            decoder: Decompressor::new(),
            stats: PartitionStats::default(),
        }
    }

    /// Secondary use of spare capacity. Shortcuts can always evict these
    /// members, never the reverse. Input is the entire finalized RFRC/RFRP
    /// body, including absolute node offsets and dictionary identifiers.
    pub(crate) fn gzip(
        &mut self,
        c: &mut Compressor,
        dense: &mut Option<Compressor>,
        raw: &[u8],
    ) -> Result<Vec<u8>> {
        let Some(codec) =
            option_env!("RF_ROADS_GZIP_CODEC").filter(|_| raw.len() <= MAX_CELL_BYTES)
        else {
            return crate::encode::compress_cell(c, dense, raw);
        };
        let key = Sha256::new()
            .chain_update(if dense.is_some() {
                "roads/gzip/9+10-v1/"
            } else {
                "roads/gzip/9/"
            })
            .chain_update(codec)
            .chain_update(raw)
            .finalize()
            .into();
        if let Some(range) = self.old.index.get(&key) {
            let entry = &self.old.bytes[range.clone()];
            let mut decoded = vec![0u8; raw.len()];
            if self.decoder.gzip_decompress(entry, &mut decoded).ok() == Some(raw.len())
                && decoded == raw
            {
                self.stats.gzip_reused += 1;
                self.next.retain(key, entry, self.budget, 0);
                return Ok(entry.to_vec());
            }
        }
        let data = crate::encode::compress_cell(c, dense, raw)?;
        if data.len() <= MAX_CELL_BYTES {
            self.next.retain(key, &data, self.budget, 0)
        }
        Ok(data)
    }

    /// Arc order breaks equal-cost ties. Include it, terminal membership,
    /// effective bucket weights and the actual dimensions behind each id.
    /// Global node ids and dictionary indices may shift between builds.
    fn key(cell: &Cell, limits: &Table<Limit>) -> Key {
        let mut raw = Vec::with_capacity(16 + cell.border.len() * 4 + cell.arcs.len() * 14);
        raw.extend((cell.globals.len() as u64).to_le_bytes());
        raw.extend((cell.border.len() as u64).to_le_bytes());
        for &v in &cell.border {
            raw.extend(v.to_le_bytes());
        }
        // rows are determined by the ordered list of arc sources.
        for arc in &cell.arcs {
            raw.extend(arc.from.to_le_bytes());
            raw.extend(arc.to.to_le_bytes());
            raw.extend(arc.weight.to_le_bytes());
            raw.push(arc.flags);
            raw.push((arc.shortcut as u8) | (u8::from(arc.limit != 0) << 1));
            if arc.limit != 0 {
                for value in limits.list[arc.limit as usize - 1] {
                    raw.extend(value.to_le_bytes());
                }
            }
        }
        Sha256::digest(&raw).into()
    }

    fn pack(
        &mut self,
        arcs: &[Arc],
        local: &[u32],
        limits: &Table<Limit>,
        nodes: usize,
    ) -> Option<Vec<u8>> {
        // Dense shortcut matrices tend to have similar distances from
        // adjacent boundary sources. Encode changes in the distance to
        // each target, then differences between consecutive changes in
        // a row. This predictor needs just one u32 per local node.
        let delta = arcs.len() >= 256 && nodes <= MAX_PREDICTORS;
        let mut prior = vec![0u32; if delta { nodes } else { 0 }];
        let mut raw = Vec::new();
        // The solver emits rows in ascending boundary order. Compress
        // target deltas and omit empty dimension/flag payloads.
        for row in arcs.chunk_by(|a, b| a.from == b.from) {
            raw.v(local[row[0].from as usize]);
            raw.v(row.len());
            let mut prev = 0;
            let mut last_delta = 0i64;
            for arc in row {
                let target = local[arc.to as usize];
                raw.v(target.checked_sub(prev)?);
                prev = target;
                let metadata = u16::from(arc.flags) * 2 + u16::from(arc.limit != 0);
                // The low bit marks optional metadata. If a future solver
                // emits a weight wider than 31 bits, skip caching the cell.
                let absolute = arc.weight.checked_mul(2)?;
                let code = if delta {
                    let old = std::mem::replace(&mut prior[target as usize], arc.weight);
                    let change = i64::from(arc.weight) - i64::from(old);
                    let residual = change - last_delta;
                    last_delta = change;
                    (((residual << 1) ^ (residual >> 63)) as u64) << 1
                } else {
                    u64::from(absolute)
                };
                raw.v(code | u64::from(metadata != 0));
                if metadata != 0 {
                    raw.v(metadata)
                }
                if arc.limit != 0 {
                    for value in limits.list[arc.limit as usize - 1] {
                        raw.v(value);
                    }
                }
                if raw.len() > MAX_CELL_BYTES {
                    return None;
                }
            }
        }
        let mut bytes = vec![0; 4 + self.encoder.gzip_compress_bound(raw.len())];
        let header = raw.len() as u32 | if delta { DELTA_WEIGHTS } else { 0 };
        bytes[..4].copy_from_slice(&header.to_le_bytes());
        let n = self.encoder.gzip_compress(&raw, &mut bytes[4..]).ok()?;
        bytes.truncate(n + 4);
        Some(bytes)
    }

    fn unpack(
        decoder: &mut Decompressor,
        data: &[u8],
        cell: &Cell,
        limits: &mut Table<Limit>,
    ) -> Result<Vec<Arc>> {
        let header = u32::from_le_bytes(data[..4].try_into()?);
        let delta = header & DELTA_WEIGHTS != 0;
        let len = (header & !DELTA_WEIGHTS) as usize;
        ensure!(
            !delta || cell.globals.len() <= MAX_PREDICTORS,
            "Oversize prediction table"
        );
        let mut prior = vec![0u32; if delta { cell.globals.len() } else { 0 }];
        ensure!(len <= MAX_CELL_BYTES, "Oversize shortcut cache entry");
        let mut buf = vec![0; len.max(1)];
        let size = decoder
            .gzip_decompress(&data[4..], &mut buf)
            .map_err(|e| anyhow::anyhow!("Damaged shortcuts: {e}"))?;
        ensure!(len == size, "Truncated shortcut cache entry");
        let mut raw = Cursor(&buf[..len]);
        let mut arcs = Vec::new();
        let mut dimensions = Vec::new();
        while !raw.0.is_empty() {
            let from = usize::try_from(raw.v()?)?;
            let count = usize::try_from(raw.v()?)?;
            ensure!(
                count > 0 && count <= cell.border.len(),
                "Invalid shortcut count"
            );
            let mut to = 0usize;
            let mut last_delta = 0i64;
            for _ in 0..count {
                to = to
                    .checked_add(usize::try_from(raw.v()?)?)
                    .context("Invalid shortcut target")?;
                let code = raw.v()?;
                let weight = if delta {
                    let residual = (code >> 2) as i64 ^ -(((code >> 1) & 1) as i64);
                    last_delta = last_delta
                        .checked_add(residual)
                        .context("Invalid weight change")?;
                    let prior = prior.get_mut(to).context("Invalid shortcut target")?;
                    *prior = u32::try_from(
                        i64::from(*prior)
                            .checked_add(last_delta)
                            .context("Invalid weight")?,
                    )?;
                    *prior
                } else {
                    u32::try_from(code)? >> 1
                };
                let flags = if code & 1 != 0 { raw.v()? } else { 0 };
                ensure!(from != to && weight > 0, "Invalid shortcut");
                if flags & 1 != 0 {
                    let mut physical = [0; 4];
                    for v in &mut physical {
                        *v = u32::try_from(raw.v()?)?;
                    }
                    dimensions.push((arcs.len(), physical));
                }
                arcs.push(Arc {
                    from: *cell.globals.get(from).context("Invalid shortcut source")?,
                    to: *cell.globals.get(to).context("Invalid shortcut target")?,
                    weight,
                    flags: u8::try_from(flags >> 1)?,
                    limit: 0,
                    shortcut: true,
                });
            }
        }
        // Intern in the original traversal order only after decoding has
        // succeeded, keeping clean builds and cache hits byte-identical.
        for (i, dims) in dimensions {
            arcs[i].limit = limits.id(dims);
        }
        Ok(arcs)
    }

    pub(super) fn contract(
        &mut self,
        cell: &Cell,
        local: &[u32],
        limits: &mut Table<Limit>,
    ) -> Result<Vec<Arc>> {
        if cell.border.len() < 2 {
            return Ok(Vec::new());
        }
        let key = Self::key(cell, limits);
        if let Some(range) = self.old.index.get(&key) {
            let entry = &self.old.bytes[range.clone()];
            if let Ok(arcs) = Self::unpack(&mut self.decoder, entry, cell, limits) {
                self.stats.reused += 1;
                self.next.insert(key, cell, entry, self.budget);
                return Ok(arcs);
            }
        }
        self.stats.rebuilt += 1;
        let arcs = cell.contract(limits)?;
        if let Some(bytes) = self.pack(&arcs, local, limits, cell.globals.len()) {
            self.next.insert(key, cell, &bytes, self.budget);
        }
        Ok(arcs)
    }

    fn persist(&mut self) -> Result<()> {
        if self.next.entries.is_empty() {
            if !self.old.bytes.is_empty() {
                fs::remove_file(&self.path)?;
            }
            return Ok(());
        }
        let next = self.next.bytes();
        if self.old.bytes != next {
            let pending = self.path.with_extension("partial");
            let name = pending.file_name().context("Missing cache filename")?;
            let mut temp = tempfile::Builder::new()
                .prefix(name)
                .rand_bytes(0)
                .tempfile_in(self.path.parent().context("Missing cache parent")?)?;
            temp.write_all(&next)?;
            temp.persist(&self.path)?;
        }
        self.stats.bytes = next.len() as u64;
        Ok(())
    }
    pub(crate) fn finish(mut self) -> PartitionStats {
        if let Err(err) = self.persist() {
            eprintln!("Road shortcut cache not updated: {err}");
        }
        self.stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        encode,
        extract::{Edge, Graph, Segment},
        profile::Road,
    };
    use serde_json::json;

    fn link(g: &mut Graph, from: u32, to: u32, weight: u32, road: u32) {
        let start = g.geometry.len() as u32;
        g.geometry
            .extend([g.nodes[from as usize], g.nodes[to as usize]]);
        g.edges.push(Edge {
            from,
            to,
            weight,
            segment: g.segments.len() as u32,
            ban: 0,
            reach: 0,
            sign: 0,
        });
        g.segments.push(Segment {
            road,
            geom_start: start,
            geom_end: start + 2,
            reverse: false,
            dm: 100,
            junction: 0,
        });
    }

    // A bidirectional ring with distinct leaves and multiple levels. A
    // new cross-ring arc changes border membership in two distant cells.
    fn graph(weight: u32, crossing: bool) -> Graph {
        let mut g = Graph {
            nodes: (0..1024).map(|i| [i * 100, 0]).collect(),
            ..Default::default()
        };
        let limit = g.tables.limits.id([350, 0, 0, 0]);
        g.roads.push(Road {
            class: 0,
            limit,
            ..Default::default()
        });
        let limit = g.tables.limits.id([0, 5000, 0, 0]);
        g.roads.push(Road {
            class: 0,
            limit,
            flags: 2,
            ..Default::default()
        });
        for u in 0..1024 {
            let v = (u + 1) % 1024;
            link(&mut g, u, v, if u == 20 { weight } else { 20 }, u % 2);
            link(&mut g, v, u, 21, u % 2);
        }
        if crossing {
            link(&mut g, 30, 788, 2, 0);
            g.portals.insert(
                "neighbor".to_owned(),
                vec![(311, g.nodes[30]), (718, g.nodes[788])],
            );
        }
        g
    }

    fn files(root: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
        fn visit(base: &Path, at: &Path, all: &mut BTreeMap<PathBuf, Vec<u8>>) -> Result<()> {
            for item in fs::read_dir(at)? {
                let path = item?.path();
                if path.is_dir() {
                    visit(base, &path, all)?;
                } else {
                    all.insert(path.strip_prefix(base)?.to_owned(), fs::read(path)?);
                }
            }
            Ok(())
        }
        let mut out = BTreeMap::new();
        visit(root, root, &mut out)?;
        Ok(out)
    }
    fn build(
        dir: &Path,
        weight: u32,
        crossing: bool,
        cache: Option<&Path>,
    ) -> Result<PartitionStats> {
        let options = json!({
            "leafNodes":64,"fanout":2,"topMaxCells":2,"shards":2,
            "timeBuckets":[{"name":"traffic","classFactors":{"motorway":1.2}}],
        });
        let mut cache = cache.map(|p| PartitionCache::open(p, "car", 1000));
        encode::write(
            dir,
            graph(weight, crossing),
            "car",
            &options,
            1000,
            cache.as_mut(),
        )?;
        Ok(cache.map(PartitionCache::finish).unwrap_or_default())
    }

    #[test]
    fn affected_ancestors_and_new_crossings_match_a_clean_build_byte_for_byte() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let initial = build(&root.join("initial"), 20, false, Some(root))?;
        assert!(initial.rebuilt > 20 && initial.reused == 0);
        let mut old = files(&root.join("initial/top"))?;
        for (i, (cost, link)) in [(37, false), (37, true), (20, false)]
            .into_iter()
            .enumerate()
        {
            let warm = root.join(format!("warm{i}"));
            let clean = root.join(format!("clean{i}"));
            let stats = build(&warm, cost, link, Some(root))?;
            assert!(stats.rebuilt > 0 && stats.reused > 0, "{stats:?}");
            build(&clean, cost, link, None)?;
            assert_eq!(files(&clean)?, files(&warm)?);
            let current = files(&warm.join("top"))?;
            assert_ne!(old, current);
            old = current;
        }
        Ok(())
    }

    #[test]
    fn cache_corruption_or_absence_does_not_change_output() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let clean = root.join("original");
        build(&clean, 20, false, Some(root))?;
        let path = root.join("road-shortcuts-car.cache");
        let expected = fs::read(&path)?;
        let pending = path.with_extension("partial");
        fs::write(&pending, b"interrupted")?;
        let warm = root.join("again");
        let hit = build(&warm, 20, false, Some(root))?;
        assert!(hit.reused > 0 && hit.rebuilt == 0);
        assert!(!pending.exists());
        assert_eq!(fs::read(&path)?, expected);
        let mut damaged = expected.clone();
        damaged[51] ^= 1;
        for bytes in [
            damaged,
            expected[..20].to_vec(),
            b"obsolete".to_vec(),
            vec![0; 131073],
        ] {
            fs::write(&path, bytes)?;
            let out = tempfile::tempdir_in(root)?;
            let result = build(out.path(), 20, false, Some(root))?;
            assert_eq!(result.reused, 0);
            assert_eq!(files(out.path())?, files(&clean)?);
            assert_eq!(fs::read(&path)?, expected);
        }
        let missing = tempfile::tempdir_in(root)?;
        build(missing.path(), 20, false, Some(&root.join("missing")))?;
        assert_eq!(files(missing.path())?, files(&clean)?);
        Ok(())
    }

    fn three_nodes(base: u32, limit: u32) -> Cell {
        let edge = |from, to| Arc {
            from,
            to,
            limit,
            weight: 10,
            shortcut: false,
            flags: 4,
        };
        Cell {
            globals: vec![base, base + 1, base + 2],
            border: vec![0, 2],
            rows: vec![0, 1, 2, 2],
            arcs: vec![edge(0, 1), edge(1, 2)],
        }
    }

    #[test]
    fn cached_arcs_follow_node_and_limit_renumbering() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut limits = Table::default();
        let dims = [320, 0, 0, 0];
        let first = three_nodes(0, limits.id(dims));
        let mut cache = PartitionCache::open(tmp.path(), "car", 512);
        cache.contract(&first, &[0, 1, 2], &mut limits)?;
        cache.finish();
        let mut limits = Table::default();
        limits.id([0, 100, 0, 0]);
        let mut second = three_nodes(3, limits.id(dims));
        let mut cache = PartitionCache::open(tmp.path(), "car", 512);
        let local = &[0, 0, 0, 0, 1, 2];
        let arcs = cache.contract(&second, local, &mut limits)?;
        assert_eq!(cache.stats.reused, 1);
        assert_eq!(
            (arcs[0].from, arcs[0].to, arcs[0].limit, arcs[0].flags),
            (3, 5, 2, 4)
        );
        second.arcs[0].limit = 1;
        let arcs = cache.contract(&second, local, &mut limits)?;
        assert_eq!(limits.list[arcs[0].limit as usize - 1], [320, 100, 0, 0]);
        second.arcs[0].limit = 2;
        second.arcs[1].flags = 1;
        let arcs = cache.contract(&second, local, &mut limits)?;
        assert_eq!(arcs[0].flags, 5);
        assert_eq!(cache.stats.rebuilt, 2);
        Ok(())
    }

    #[test]
    fn oversized_weight_skips_only_the_cache_entry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cache = PartitionCache::open(dir.path(), "car", 512);
        let limits = Table::default();
        let mut cell = three_nodes(0, 0);
        cell.arcs[0].weight = u32::MAX / 2;
        let local = [0, 1, 2];
        let bytes = cache
            .pack(&cell.arcs, &local, &limits, cell.globals.len())
            .expect("largest 31-bit weight");
        let decoded =
            PartitionCache::unpack(&mut cache.decoder, &bytes, &cell, &mut Table::default())?;
        assert_eq!(decoded[0].weight, u32::MAX / 2);
        cell.arcs[0].weight += 1;
        assert!(cache
            .pack(&cell.arcs, &local, &limits, cell.globals.len())
            .is_none());
        Ok(())
    }

    #[test]
    fn eviction_keeps_cache_under_budget() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut cache = PartitionCache::open(tmp.path(), "foot", 512);
        cache.budget = 300;
        let mut limits = Table::default();
        for i in 1..100 {
            let mut cell = three_nodes(0, 0);
            cell.arcs[0].weight = i;
            cache.contract(&cell, &[0, 1, 2], &mut limits)?;
        }
        let stats = cache.finish();
        assert!(stats.bytes > 0 && stats.bytes <= 300);
        let cached = Previous::load(&tmp.path().join("road-shortcuts-foot.cache"), 300)?;
        assert!(!cached.index.is_empty() && cached.index.len() < 100);
        Ok(())
    }

    #[test]
    fn new_cross_cell_road_reuses_other_partitions_and_matches_clean_output() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let config = json!({"leafNodes":80,"fanout":2,"topMaxCells":2,"shards":2});
        let build = |name: &str, edit: bool, cached: bool| -> Result<PartitionStats> {
            let mut g = graph(20, true);
            if edit {
                g.nodes.push([1234, 0]);
                link(&mut g, 12, 1024, 20, 0);
                link(&mut g, 1024, 770, 20, 1);
            }
            let mut cache = cached.then(|| PartitionCache::open(root, "car", 1_000_000));
            encode::write(
                &root.join(name),
                g,
                "car",
                &config,
                1_000_000,
                cache.as_mut(),
            )?;
            Ok(cache.map(PartitionCache::finish).unwrap_or_default())
        };
        build("seed", false, true)?;
        let stats = build("warm", true, true)?;
        assert!(stats.rebuilt > 0 && stats.reused > 0, "{stats:?}");
        if option_env!("RF_ROADS_GZIP_CODEC").is_some() {
            assert!(stats.gzip_reused > 0, "{stats:?}");
        }
        build("clean", true, false)?;
        let seed = files(&root.join("seed/shards"))?;
        let warm = files(&root.join("warm/shards"))?;
        assert!(warm
            .iter()
            .any(|(path, bytes)| seed.get(path) == Some(bytes)));
        assert!(warm.keys().any(|path| !seed.contains_key(path)));
        assert!(files(&root.join("warm"))? == files(&root.join("clean"))?);
        Ok(())
    }

    #[test]
    fn dense_distances_round_trip_large_signed_changes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut cache = PartitionCache::open(tmp.path(), "car", 512);
        let mut cell = three_nodes(0, 0);
        cell.globals = (0..20).collect();
        cell.border = cell.globals.clone();
        let mut arcs = Vec::new();
        let mut limits = Table::default();
        let limit = limits.id([320, 0, 0, 0]);
        for from in 0..20 {
            for to in 0..20 {
                if from != to {
                    arcs.push(Arc {
                        from,
                        to,
                        weight: if (from + to) % 2 == 0 {
                            1
                        } else {
                            u32::MAX / 2
                        },
                        flags: 4,
                        limit,
                        shortcut: true,
                    });
                }
            }
        }
        let bytes = cache.pack(&arcs, &cell.globals, &limits, 20).unwrap();
        assert_ne!(
            u32::from_le_bytes(bytes[..4].try_into()?) & DELTA_WEIGHTS,
            0
        );
        let decoded = PartitionCache::unpack(&mut cache.decoder, &bytes, &cell, &mut limits)?;
        assert_eq!(decoded.len(), arcs.len());
        for (a, b) in arcs.iter().zip(decoded) {
            assert_eq!(
                (a.from, a.to, a.weight, a.flags, a.limit),
                (b.from, b.to, b.weight, b.flags, b.limit)
            );
        }
        arcs[0].weight = u32::MAX;
        assert!(cache.pack(&arcs, &cell.globals, &limits, 20).is_none());
        Ok(())
    }
}

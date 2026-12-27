//! rfroutegraph-v1 codecs. Every object is an independently checksummed
//! gzip member. The manifest is the final write, after all pack names exist.
#[path = "../../pack_boundary.rs"]
mod pack_boundary;
use crate::{
    extract::{Graph, Point},
    overlay::{bounds, Hierarchy, Layout, PartitionCache},
    profile::{classes, Tables},
};
use anyhow::{ensure, Result};
use libdeflater::{CompressionLvl, Compressor};
use rayon::prelude::*;
use rustc_hash::FxHashMap as HashMap;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
};
pub(crate) trait Binary {
    fn v(&mut self, v: impl TryInto<u64>);
    fn z(&mut self, v: i64);
    fn string(&mut self, value: &str);
    fn point_delta(&mut self, a: Point, b: Point);
}
impl Binary for Vec<u8> {
    fn v(&mut self, v: impl TryInto<u64>) {
        let mut v = v.try_into().ok().expect("unsigned column");
        while v >= 128 {
            self.push((v & 127) as u8 | 128);
            v >>= 7
        }
        self.push(v as u8);
    }
    fn z(&mut self, v: i64) {
        self.v(((v << 1) ^ (v >> 63)) as u64)
    }
    fn string(&mut self, value: &str) {
        self.v(value.len());
        self.extend(value.as_bytes())
    }
    fn point_delta(&mut self, a: Point, b: Point) {
        self.z(a[0] as i64 - b[0] as i64);
        self.z(a[1] as i64 - b[1] as i64)
    }
}
pub(crate) fn gzip(compressor: &mut Compressor, data: &[u8]) -> Result<Vec<u8>> {
    let mut out = vec![0; compressor.gzip_compress_bound(data.len())];
    let bytes = compressor
        .gzip_compress(data, &mut out)
        .map_err(|e| anyhow::anyhow!("gzip: {e}"))?;
    out.truncate(bytes);
    Ok(out)
}
/// Retain the original member unless a denser parse improves on level nine.
/// Small routing cells rarely amortize a second pass.
pub(crate) fn compress_cell(
    standard: &mut Compressor,
    dense: &mut Option<Compressor>,
    raw: &[u8],
) -> Result<Vec<u8>> {
    let base = gzip(standard, raw)?;
    if raw.len() >= 4096 {
        if let Some(dense) = dense {
            let other = gzip(dense, raw)?;
            if other.len() < base.len() {
                return Ok(other);
            }
        }
    }
    Ok(base)
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn object(out: &Path, prefix: &str, bytes: &[u8], suffix: &str) -> Result<String> {
    let file = format!("{prefix}.{}.bin{suffix}", &hash(bytes)[..24]);
    fs::write(out.join(&file), bytes)?;
    Ok(file)
}
struct Pointer {
    index: usize,
    offset: usize,
    length: usize,
    logical: usize,
    digest: [u8; 32],
}
impl Pointer {
    fn encode(&self, bytes: &mut Vec<u8>) {
        bytes.v(self.index);
        bytes.v(self.offset);
        bytes.v(self.length);
        bytes.v(self.logical);
        bytes.extend(self.digest)
    }
}
#[derive(Default)]
struct Pack {
    buffer: Vec<u8>,
    index: usize,
    prefix: usize,
}
struct Writer {
    id: String,
    dir: String,
    path: PathBuf,
    capacity: usize,
    content_defined: bool,
    names: Vec<String>,
    packs: [Pack; 2],
}
impl Writer {
    fn new(
        out: &Path,
        id: String,
        dir: String,
        capacity: usize,
        content_defined: bool,
    ) -> Result<Self> {
        let path = out.join(&dir);
        fs::create_dir_all(&path)?;
        Ok(Self {
            id,
            dir,
            path,
            capacity: if content_defined {
                capacity.min(1024 * 1024)
            } else {
                capacity
            },
            content_defined,
            names: vec![],
            packs: Default::default(),
        })
    }
    fn flush(&mut self, stream: usize) -> Result<()> {
        let pack = &mut self.packs[stream];
        if !pack.buffer.is_empty() {
            self.names[pack.index] = object(
                &self.path,
                &format!("{:04}", pack.prefix),
                &pack.buffer,
                ".gz",
            )?;
            pack.buffer.clear();
        }
        Ok(())
    }
    fn add(
        &mut self,
        c: &mut Compressor,
        dense: &mut Option<Compressor>,
        stream: usize,
        raw: &[u8],
    ) -> Result<Pointer> {
        self.add_compressed(stream, raw.len(), compress_cell(c, dense, raw)?, None)
    }
    fn add_compressed(
        &mut self,
        stream: usize,
        logical: usize,
        compressed: Vec<u8>,
        leaf_id: Option<usize>,
    ) -> Result<Pointer> {
        if self.packs[stream].buffer.len() + compressed.len() > self.capacity {
            self.flush(stream)?
        }
        let pack = &mut self.packs[stream];
        if pack.buffer.is_empty() {
            pack.index = self.names.len();
            // The directory still addresses packs by ordinal. Name leaf
            // packs by their first leaf so an earlier spill cannot rename
            // every later object. Numeric prefixes are reader/GC compatible.
            pack.prefix = if self.content_defined {
                // Keep the key stable when the same content changes ordinal.
                stream
            } else {
                leaf_id.map_or(pack.index, |id| id * 2 + stream)
            };
            self.names.push(String::new())
        }
        let result = Pointer {
            index: pack.index,
            offset: pack.buffer.len(),
            length: compressed.len(),
            logical,
            digest: Sha256::digest(&compressed).into(),
        };
        pack.buffer.extend(compressed);
        if self.content_defined
            && pack_boundary::cut(
                pack.buffer.len(),
                result.length,
                &result.digest,
                self.capacity,
            )
        {
            self.flush(stream)?;
        }
        Ok(result)
    }
    fn close(&mut self) -> Result<()> {
        for i in 0..2 {
            self.flush(i)?;
            self.packs[i].buffer = vec![]
        }
        Ok(())
    }
}
pub(crate) struct Bucket {
    pub name: String,
    pub rules: Vec<[u8; 3]>,
    pub factors: Vec<u32>,
    pub banned: Vec<bool>,
}
fn buckets(mode: &str, config: &Value, table: &Tables) -> Result<Vec<Bucket>> {
    let mut result = vec![Bucket {
        name: "base".to_owned(),
        rules: vec![],
        factors: vec![1000; classes(mode).len()],
        banned: vec![false; table.turns.list.len()],
    }];
    for b in config["timeBuckets"].as_array().into_iter().flatten() {
        let name = b["name"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("Missing bucket name"))?
            .to_owned();
        let mut rules = vec![];
        for rule in b["rules"].as_array().into_iter().flatten() {
            let read = |f: &str| {
                rule[f]
                    .as_u64()
                    .and_then(|v| u8::try_from(v).ok())
                    .ok_or_else(|| anyhow::anyhow!("Invalid {f} in bucket {name}"))
            };
            let row = [read("dayMask")?, read("startHour")?, read("endHour")?];
            ensure!(
                row[0] <= 127 && row[1] < 24 && row[2] <= 24,
                "Invalid time bucket rule"
            );
            rules.push(row);
        }
        let mut factors = Vec::new();
        for &(class, _) in classes(mode) {
            let factor = b["classFactors"][class].as_f64().unwrap_or(1.);
            ensure!(
                (0.001..=1000.).contains(&factor),
                "Invalid factor for {class}"
            );
            factors.push((factor * 1000.).round() as u32);
        }
        let banned = table
            .turns
            .list
            .iter()
            .map(|ban| {
                !rules.is_empty()
                    && rules.iter().all(|&[mask, start, end]| {
                        u32::from(mask) & ban[0] == u32::from(mask)
                            && start as u32 * 60 >= ban[1]
                            && end as u32 * 60 <= ban[2]
                    })
            })
            .collect();
        result.push(Bucket {
            name,
            rules,
            factors,
            banned,
        })
    }
    Ok(result)
}

fn width(delta: u32) -> usize {
    if delta <= 255 {
        1
    } else if delta <= 65535 {
        2
    } else {
        4
    }
}
fn span(b: [i32; 4], d: usize) -> u32 {
    (b[d + 2] as i64 - b[d] as i64) as u32
}
pub(crate) struct SharedBlock {
    raw_len: usize,
    compressed: Vec<u8>,
}

type Mappings<const N: usize> = [Vec<u32>; N];

fn line(g: &Graph, edge: usize) -> (std::borrow::Cow<'_, [Point]>, bool) {
    let e = &g.edges[edge];
    let s = &g.segments[e.segment as usize];
    let raw = g.points(s);
    let reverse = g.nodes[e.to as usize] < g.nodes[e.from as usize];
    let points = if reverse != s.reverse {
        std::borrow::Cow::Owned(raw.iter().rev().copied().collect())
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    (points, reverse)
}

// RFRP2 has seven independent coordinate streams in one compressed
// range. Membership only controls shape visibility. Edge access and
// turn costs are always taken from the selected profile's topology.
pub(crate) fn shared_geometry<const N: usize>(
    graphs: &[Graph; N],
    layouts: &[Layout; N],
    bits: [u8; N],
) -> Result<(Vec<SharedBlock>, Mappings<N>)> {
    let mut c = Compressor::new(CompressionLvl::new(9).unwrap());
    let mut blocks = Vec::new();
    let mut mappings = graphs.each_ref().map(|g| vec![0; g.edges.len()]);
    for id in 0..layouts[0].leaves.len() {
        let mut keys = HashMap::<Vec<Point>, usize>::default();
        let mut masks = Vec::<u8>::new();
        for (i, l) in layouts.iter().enumerate() {
            for &edge in &l.edge_ids[l.range(id)] {
                let (points, reverse) = line(&graphs[i], edge as usize);
                let index = if let Some(&index) = keys.get(points.as_ref()) {
                    index
                } else {
                    let index = keys.len();
                    keys.insert(points.into_owned(), index);
                    masks.push(0);
                    index
                };
                masks[index] |= bits[i];
                mappings[i][edge as usize] = (index as u32) * 2 + reverse as u32;
            }
        }
        let mut lines = vec![Vec::new(); keys.len()];
        for (points, index) in keys {
            lines[index] = points;
        }
        let mut raw = b"RFRP".to_vec();
        raw.v(2);
        raw.v(id);
        let mut counts = [0u32; N];
        let mut refs = vec![[0u32; N]; lines.len()];
        for mask in 1..=7 {
            let mut stream = Vec::new();
            let count = masks.iter().filter(|&&m| m == mask).count();
            if count > 0 {
                stream.v(count);
                let mut last = [0, 0];
                for (j, points) in lines.iter().enumerate() {
                    if masks[j] != mask {
                        continue;
                    }
                    for (i, n) in counts.iter_mut().enumerate() {
                        if mask & bits[i] != 0 {
                            refs[j][i] = *n;
                            *n += 1;
                        }
                    }
                    stream.v(points.len());
                    stream.point_delta(points[0], last);
                    last = points[0];
                    for pair in points.windows(2) {
                        stream.point_delta(pair[1], pair[0]);
                    }
                }
            }
            raw.v(stream.len());
            raw.extend(stream);
        }
        for (i, l) in layouts.iter().enumerate() {
            for &edge in &l.edge_ids[l.range(id)] {
                let r = &mut mappings[i][edge as usize];
                *r = refs[(*r >> 1) as usize][i] * 2 + (*r & 1);
            }
        }
        blocks.push(SharedBlock {
            raw_len: raw.len(),
            compressed: gzip(&mut c, &raw)?,
        });
    }
    Ok((blocks, mappings))
}

fn leaf(
    g: &Graph,
    l: &Layout,
    id: usize,
    b: [i32; 4],
    mapping: Option<&[u32]>,
    compact: bool,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let range = l.leaves[id].clone();
    let mut data = b"RFRC".to_vec();
    data.v(if compact { 15 } else { 14 });
    data.v(id);
    data.v(range.start);
    data.v(range.len());
    data.z(b[0] as i64);
    data.z(b[1] as i64);
    let widths = [width(span(b, 0)), width(span(b, 1))];
    data.extend(widths.map(|v| v as u8));
    for d in 0..2 {
        for p in &g.nodes[range.clone()] {
            let delta = (p[d] as i64 - b[d] as i64) as u32;
            data.extend(&delta.to_le_bytes()[..widths[d]])
        }
    }
    data.v(l.range(id).len());
    let mut polylines = Vec::new();
    let mut bends = Vec::new();
    let mut defined = 0;
    let mut geom_ids: HashMap<Vec<Point>, usize> = HashMap::default();
    for node in range.clone() {
        data.v(l.row[node + 1] - l.row[node]);
        for &index in &l.edge_ids[l.row[node] as usize..l.row[node + 1] as usize] {
            let e = &g.edges[index as usize];
            let s = &g.segments[e.segment as usize];
            let road = g.road(e);
            let d = s.reverse as usize;
            data.z(e.to as i64 - node as i64);
            data.v(e.weight);
            data.v(s.dm);
            data.v(road.name);
            data.v(road.class);
            data.v(s.junction);
            data.v(road.posted[d]);
            data.v(road.cond);
            data.v(e.sign);
            data.v(road.limit);
            data.v(e.ban);
            data.v(road.toll);
            data.v(road.panel[d]);
            data.v(e.reach);
            data.v(road.flags);
            let lane = road.lane[d];
            if lane == 0 {
                data.v(0)
            } else {
                let values = &g.tables.lanes.list[lane as usize - 1];
                data.v(values.len() / 2);
                for &v in values {
                    data.v(v)
                }
            }
            if !range.contains(&(e.to as usize)) {
                data.point_delta(g.nodes[e.to as usize], g.nodes[node])
            }
            if let Some(refs) = mapping {
                data.v(refs[index as usize]);
                continue;
            }
            let (points, reverse) = line(g, index as usize);
            let geom = if let Some(&existing) = geom_ids.get(points.as_ref()) {
                existing
            } else {
                let i = geom_ids.len();
                if compact {
                    let (mut a, mut b) = (g.nodes[node], g.nodes[e.to as usize]);
                    if reverse {
                        std::mem::swap(&mut a, &mut b);
                    }
                    ensure!(
                        points.len() >= 2 && points[0] == a && *points.last().unwrap() == b,
                        "Shape endpoints differ from topology in cell {id}"
                    );
                    // The first occurrence defines the canonical line. Reuse
                    // the cell coordinates (including the cross-cell endpoint)
                    // and store only the interior deltas once for all copies.
                    bends.v(points.len() - 2);
                    for pair in points[..points.len() - 1].windows(2) {
                        bends.point_delta(pair[1], pair[0]);
                    }
                }
                geom_ids.insert(points.into_owned(), i);
                i
            };
            // Back-reference from the current dictionary end. A new
            // shape and the most recent shape must have distinct codes.
            if compact {
                let first = geom == defined;
                if first {
                    defined += 1;
                }
                let back = if first { 0 } else { defined - geom };
                data.v(back * 2 + usize::from(reverse));
            } else {
                data.v(geom * 2 + usize::from(reverse))
            }
        }
    }
    if compact || mapping.is_some() {
        data.extend(bends);
        return Ok((data, Vec::new()));
    }
    polylines.resize(geom_ids.len(), Vec::new());
    for (points, index) in geom_ids {
        polylines[index] = points;
    }
    let mut geometry = b"RFRP".to_vec();
    geometry.v(1);
    geometry.v(id);
    geometry.v(polylines.len());
    let mut last = [0, 0];
    for points in polylines {
        geometry.v(points.len());
        geometry.point_delta(points[0], last);
        last = points[0];
        for pair in points.windows(2) {
            geometry.point_delta(pair[1], pair[0])
        }
    }
    Ok((data, geometry))
}

fn portals(out: &Path, g: &Graph, compressor: &mut Compressor) -> Result<(Value, usize)> {
    let mut payload = vec![];
    let mut directory = json!({});
    let mut count = 0;
    for (neighbor, entries) in &g.portals {
        if entries.is_empty() {
            continue;
        }
        let mut ids = b"RFPI2".to_vec();
        let mut records = b"RFPR2".to_vec();
        ids.v(entries.len());
        records.v(entries.len());
        let mut last_id = 0;
        let mut last = [0, 0];
        for &(id, pt) in entries {
            ids.v(id - last_id);
            records.v(id - last_id);
            records.point_delta(pt, last);
            last_id = id;
            last = pt;
        }
        let mut append = |buf: &[u8]| -> Result<Value> {
            let bytes = gzip(compressor, buf)?;
            let pointer =
                json!({"offset":payload.len(),"length":bytes.len(),"checksum":hash(&bytes)});
            payload.extend(bytes);
            Ok(pointer)
        };
        directory[neighbor] =
            json!({"count":entries.len(),"ids":append(&ids)?,"records":append(&records)?});
        count += entries.len();
    }
    let file = object(out, "portals", &payload, "")?;
    Ok((
        json!({"format":"rfrouteportals-v2","file":file,"neighbors":directory}),
        count,
    ))
}

fn encode_tables(data: &mut Vec<u8>, t: &Tables, buckets: &[Bucket]) {
    data.v(t.speeds.list.len());
    for rule in &t.speeds.list {
        for &v in rule {
            data.v(v)
        }
    }
    data.v(t.signs.list.len());
    for sign in &t.signs.list {
        for s in sign {
            data.string(s)
        }
    }
    data.v(t.limits.list.len());
    for set in &t.limits.list {
        for &v in set {
            data.v(v)
        }
    }
    data.v(t.tolls.list.len());
    for (cents, unit) in &t.tolls.list {
        data.v(*cents);
        data.string(unit)
    }
    data.v(t.panels.list.len());
    for panel in &t.panels.list {
        data.string(panel)
    }
    data.v(t.turns.list.len());
    for ban in &t.turns.list {
        for &v in ban {
            data.v(v)
        }
    }
    data.v(buckets.len());
    for bucket in buckets {
        data.string(&bucket.name);
        data.v(bucket.rules.len());
        for rule in &bucket.rules {
            data.extend(rule)
        }
        data.v(bucket.factors.len());
        for &v in &bucket.factors {
            data.v(v)
        }
    }
}
pub(crate) fn write(
    out: &Path,
    g: Graph,
    mode: &str,
    config: &Value,
    pbf_bytes: u64,
    reuse: Option<&mut PartitionCache>,
) -> Result<Value> {
    publish(out, independent(out, g, mode, config, pbf_bytes, reuse)?)
}

pub(crate) fn independent(
    out: &Path,
    mut g: Graph,
    mode: &str,
    config: &Value,
    pbf_bytes: u64,
    reuse: Option<&mut PartitionCache>,
) -> Result<Value> {
    let layout = mode_layout(&mut g, config);
    write_graph(
        out,
        g,
        mode,
        config,
        layout,
        if config["compact"] == true {
            Encoding::Compact(pbf_bytes, reuse)
        } else {
            Encoding::Single(pbf_bytes, reuse)
        },
    )
}

pub(crate) fn compact(
    out: &Path,
    mut g: Graph,
    mode: &str,
    config: &Value,
    bytes: u64,
) -> Result<Value> {
    let layout = mode_layout(&mut g, config);
    write_graph(out, g, mode, config, layout, Encoding::Compact(bytes, None))
}

fn mode_layout(g: &mut Graph, config: &Value) -> Layout {
    let option =
        |key: &str, default: usize| config[key].as_u64().unwrap_or(default as u64) as usize;
    let size = option("leafNodes", 1280).max(64);
    let fanout = option("fanout", 8).clamp(2, 65536);
    let top = option("topMaxCells", 8).max(2);
    Layout::new(g, size, fanout, top)
}

enum Encoding<'a> {
    Compact(u64, Option<&'a mut PartitionCache>),
    Single(u64, Option<&'a mut PartitionCache>),
    Shared(&'a [SharedBlock], &'a [u32]),
}

pub(crate) fn write_layout(
    out: &Path,
    g: Graph,
    mode: &str,
    config: &Value,
    layout: Layout,
    blocks: &[SharedBlock],
    mapping: &[u32],
) -> Result<Value> {
    write_graph(
        out,
        g,
        mode,
        config,
        layout,
        Encoding::Shared(blocks, mapping),
    )
}

fn write_graph(
    out: &Path,
    mut g: Graph,
    mode: &str,
    config: &Value,
    layout: Layout,
    encoding: Encoding<'_>,
) -> Result<Value> {
    let option =
        |key: &str, default: usize| config[key].as_u64().unwrap_or(default as u64) as usize;
    let compact = matches!(encoding, Encoding::Compact(..));
    let (pbf_bytes, mut reuse, shared) = match encoding {
        Encoding::Compact(bytes, reuse) | Encoding::Single(bytes, reuse) => (bytes, reuse, None),
        Encoding::Shared(blocks, mapping) => (0, None, Some((blocks, mapping))),
    };
    let pack_size = option("packBytes", 2 * 1024 * 1024).max(64 * 1024);
    let pbf_part = option("targetPbfBytesPerShard", 512 * 1024 * 1024).max(1);
    let estimated = (pbf_bytes as usize)
        .div_ceil(pbf_part)
        .min(option("maxShards", 8));
    // Segment references are relative to the leaf layout. Cover both
    // coordinates and directed edges in the published order so a changed
    // partition cannot accidentally identify itself as the previous graph.
    let mut source = Sha256::new().chain_update(b"rfroutegraph-v1/leaf-data/");

    let buckets = buckets(mode, config, &g.tables)?;
    let shard_count = if shared.is_some() {
        1
    } else {
        option("shards", estimated).clamp(1, layout.top_cells())
    };
    // Small graphs fit in one conventional group. Splitting those forces
    // extra round trips without protecting much unchanged data.
    let content_defined = config["contentDefinedPacks"] == true && layout.leaves.len() > 32;
    let mut dense = (config["adaptiveRoadGzip"] == true)
        .then(|| Compressor::new(CompressionLvl::new(10).unwrap()));
    let mut writers = Vec::new();
    for i in 0..shard_count {
        let (id, dir) = if shard_count == 1 {
            ("all".to_owned(), "objects".to_owned())
        } else {
            (format!("shard-{i:02}"), format!("shards/{i:02}"))
        };
        writers.push(Writer::new(out, id, dir, pack_size, content_defined)?)
    }
    writers.push(Writer::new(
        out,
        "__top".into(),
        "top".into(),
        pack_size,
        content_defined,
    )?);
    let mut c = Compressor::new(CompressionLvl::new(9).unwrap());
    let top_width = *layout.widths.last().unwrap();
    let shard = |leaf: usize| leaf / top_width * shard_count / layout.top_cells();
    // Deterministic checkpoints keep a local size change from shifting
    // pack boundaries throughout a shard. Each leaf is roughly 10-20 KiB
    // per stream. Honor the existing hard cap for unusually dense leaves.
    let group = (pack_size / (64 * 1024)).max(8);
    let mut directory = Vec::new();
    directory.v(layout.leaves.len());
    let adaptive_gzip = config["adaptiveRoadGzip"] == true;
    let precompress = reuse.is_none();
    let shared_refs = shared.map(|(_, refs)| refs);
    for batch_start in (0..layout.leaves.len()).step_by(64) {
        let batch_end = (batch_start + 64).min(layout.leaves.len());
        let prepared: Vec<Result<_>> = (batch_start..batch_end)
            .into_par_iter()
            .map_init(
                || {
                    (
                        Compressor::new(CompressionLvl::new(9).unwrap()),
                        adaptive_gzip.then(|| Compressor::new(CompressionLvl::new(10).unwrap())),
                    )
                },
                |(lc, ld), id| -> Result<_> {
                    let range = layout.leaves[id].clone();
                    let b = bounds(g.nodes[range.clone()].iter().copied());
                    let (data, geometry) = leaf(&g, &layout, id, b, shared_refs, compact)?;
                    let gz_data = if precompress {
                        Some(compress_cell(lc, ld, &data)?)
                    } else {
                        None
                    };
                    let gz_geom = if precompress && !compact && shared.is_none() {
                        Some(compress_cell(lc, ld, &geometry)?)
                    } else {
                        None
                    };
                    Ok((id, range, b, data, geometry, gz_data, gz_geom))
                },
            )
            .collect();
        for item in prepared {
            let (id, range, b, data, geometry, gz_data, gz_geom) = item?;
            let w = &mut writers[shard(id)];
            if !content_defined && id % group == 0 {
                w.flush(0)?;
                w.flush(1)?;
            }
            directory.v(range.start);
            directory.v(range.len());
            for d in 0..2 {
                directory.z(b[d] as i64);
                directory.v(span(b, d))
            }
            directory.v(shard(id));
            if compact {
                source.update(&data);
                let bytes = match (gz_data, reuse.as_deref_mut()) {
                    (Some(pre), _) => pre,
                    (None, Some(cache)) => cache.gzip(&mut c, &mut dense, &data)?,
                    (None, None) => compress_cell(&mut c, &mut dense, &data)?,
                };
                let pointer = w.add_compressed(0, data.len(), bytes, Some(id))?;
                // Both logical columns share a checksummed range. Readers
                // resolve the alias before scheduling or inflating the member.
                pointer.encode(&mut directory);
                pointer.encode(&mut directory);
                continue;
            }
            for (stream, (raw, pre)) in [(&data, gz_data), (&geometry, gz_geom)]
                .into_iter()
                .enumerate()
            {
                if let (1, Some((blocks, _))) = (stream, shared) {
                    let block = &blocks[id];
                    source.update((block.raw_len as u64).to_le_bytes());
                    source.update(Sha256::digest(&block.compressed));
                    w.add_compressed(1, block.raw_len, block.compressed.clone(), Some(id))?
                        .encode(&mut directory);
                    continue;
                }
                source.update((raw.len() as u64).to_le_bytes());
                source.update(raw);
                let bytes = match (pre, reuse.as_deref_mut()) {
                    (Some(p), _) => p,
                    (None, Some(cache)) => cache.gzip(&mut c, &mut dense, raw)?,
                    (None, None) => compress_cell(&mut c, &mut dense, raw)?,
                };
                let pointer = w.add_compressed(stream, raw.len(), bytes, Some(id))?;
                pointer.encode(&mut directory);
            }
        }
    }

    // Overlay changes should never dirty a pack of unchanged leaf members.
    if content_defined {
        for w in &mut writers {
            w.flush(0)?;
        }
    }
    // Overlays need the directed topology and physical limits only. Free
    // shape points and lane dictionaries before allocating shortcut tables.
    drop(std::mem::take(&mut g.geometry));
    drop(std::mem::take(&mut g.tables.lanes));
    let mut levels: Vec<Vec<Vec<Pointer>>> = layout
        .widths
        .iter()
        .skip(1)
        .map(|&width| {
            (0..layout.leaves.len().div_ceil(width))
                .map(|_| vec![])
                .collect()
        })
        .collect();
    let mut top_cells: Vec<Vec<_>> = (0..layout.top_cells()).map(|_| vec![]).collect();
    let mut locals = vec![0; g.nodes.len()];
    // Shortcut paths may combine physical limits into new table entries.
    let mut limits = std::mem::take(&mut g.tables.limits);
    for bucket in &buckets {
        let mut h = Hierarchy {
            compact,
            g: &g,
            layout: &layout,
            bucket,
            limits: &mut limits,
            locals: &mut locals,
            reuse: reuse.as_deref_mut(),
        };
        for (i, pointers) in top_cells.iter_mut().enumerate() {
            let w = &mut writers[shard(i * top_width)];
            let slice = h.slice(i, |level, id, data| {
                levels[level - 1][id].push(w.add(&mut c, &mut dense, 0, &data)?);
                Ok(())
            })?;
            pointers.push(writers[shard_count].add(&mut c, &mut dense, 0, &slice)?);
        }
    }
    g.tables.limits = limits;
    directory.v(levels.len());
    let write_row =
        |directory: &mut Vec<u8>, first: usize, width: usize, pointers: Vec<Pointer>, top: bool| {
            directory.v(first);
            directory.v(width.min(layout.leaves.len() - first));
            if !top {
                directory.v(shard(first))
            }
            for pointer in pointers {
                pointer.encode(directory)
            }
        };
    // Regular overlay levels have explicit shard ids. Top slices all live
    // in the final shard and use global target node ids.
    for (offset, entries) in levels.into_iter().enumerate() {
        let width = layout.widths[offset + 1];
        directory.v(entries.len());
        for (i, pointers) in entries.into_iter().enumerate() {
            write_row(&mut directory, i * width, width, pointers, false)
        }
    }
    directory.v(1);
    directory.v(shard_count);
    directory.v(top_cells.len());
    for (i, pointers) in top_cells.into_iter().enumerate() {
        write_row(&mut directory, i * top_width, top_width, pointers, true)
    }

    let mut root = b"RFRT".to_vec();
    root.v(12);
    root.string("rfroutegraph-v1");
    root.string(&format!("{:x}", source.finalize()));
    root.v(g.nodes.len());
    root.v(g.edges.len());
    let fanouts = vec![layout.fanout; layout.widths.len() - 1];
    root.v(fanouts.len());
    for &w in &fanouts {
        root.v(w)
    }
    root.string(mode);
    root.v(classes(mode).len());
    for &(name, _) in classes(mode) {
        root.string(name)
    }
    encode_tables(&mut root, &g.tables, &buckets);
    root.v(writers.len());
    for w in &mut writers {
        w.close()?;
        root.string(&w.id);
        root.string(&w.dir);
        root.v(w.names.len());
        for file in &w.names {
            root.string(file)
        }
    }
    root.extend(directory);
    g.tables.names.list.insert(0, String::new());
    let names = gzip(&mut c, &serde_json::to_vec(&g.tables.names.list)?)?;
    root.string(&object(out, "names", &names, ".gz")?);
    let root_file = object(out, "root", &gzip(&mut c, &root)?, ".gz")?;
    let (portals, count) = portals(out, &g, &mut c)?;
    let rules:Vec<_>=g.tables.speeds.list.iter().map(|v|json!({"speedKmh":v[0],"days":v[1],"startMinute":v[2],"endMinute":v[3],"monthStart":v[4],"monthEnd":v[5]})).collect();
    let manifest = json!({"format":"rfroutegraph-v1","root":root_file,"profile":mode,"condRules":rules,
       "nodes":g.nodes.len(),"edges":g.edges.len(),"leaves":layout.leaves.len(),"levels":fanouts,
       "buckets":buckets.iter().map(|b|&b.name).collect::<Vec<_>>(),"shards":shard_count,"portals":portals,"portalCandidates":count});
    Ok(manifest)
}

pub(crate) fn publish(out: &Path, manifest: Value) -> Result<Value> {
    fs::write(
        out.join("manifest.json.partial"),
        serde_json::to_vec(&manifest)?,
    )?;
    fs::rename(out.join("manifest.json.partial"), out.join("manifest.json"))?;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use libdeflater::Decompressor;

    #[test]
    fn adaptive_cell_is_lossless_and_never_larger() -> Result<()> {
        let mut c = Compressor::new(CompressionLvl::new(9).unwrap());
        let mut dense = Some(Compressor::new(CompressionLvl::new(10).unwrap()));
        let mut decoder = Decompressor::new();
        for size in [5, 4095, 4096, 80000] {
            let raw: Vec<_> = (0..size).map(|i| (i * 17 % 251) as u8).collect();
            let baseline = gzip(&mut c, &raw)?;
            let candidate = compress_cell(&mut c, &mut dense, &raw)?;
            assert!(candidate.len() <= baseline.len());
            assert_eq!(compress_cell(&mut c, &mut None, &raw)?, baseline);
            let mut decoded = vec![0; size];
            assert_eq!(
                decoder.gzip_decompress(&candidate, &mut decoded).unwrap(),
                size
            );
            assert_eq!(decoded, raw);
        }
        Ok(())
    }

    #[test]
    fn packs_survive_an_earlier_split() -> Result<()> {
        let stage = tempfile::tempdir()?;
        let write = |dir: &str, insert: bool| -> Result<Vec<String>> {
            let mut w = Writer::new(stage.path(), "all".into(), dir.into(), 128, true)?;
            if insert {
                w.add_compressed(0, 128, vec![255; 128], Some(0))?;
            }
            for i in 0..12 {
                let bytes = vec![i; 32];
                let p = w.add_compressed(0, bytes.len(), bytes, Some(i.into()))?;
                assert!(p.offset + p.length <= w.capacity);
            }
            w.close()?;
            Ok(w.names)
        };
        let old = write("old", false)?;
        let new = write("new", true)?;
        assert!(old.len() >= 3);
        assert_eq!(old, &new[1..]);
        Ok(())
    }

    #[test]
    #[ignore = "set RF_EDIT_PBF to a real road extract"]
    fn road_edit_bytes() -> Result<()> {
        let input = PathBuf::from(std::env::var("RF_EDIT_PBF")?);
        let stage = tempfile::tempdir()?;
        let mut source = crate::Source::new(&input, stage.path(), 4)?;
        for cdc in [false, true] {
            let config = json!({"compact":true,"contentDefinedPacks":cdc});
            let mut old = std::collections::HashSet::new();
            for position in [None, Some(1), Some(2), Some(3)] {
                let (mut g, bytes) = source.graph("car", &config)?;
                if let Some(i) = position {
                    let at = g.edges.len() * i / 4;
                    g.edges[at].weight += 100;
                }
                let output = tempfile::tempdir()?;
                write(output.path(), g, "car", &config, bytes, None)?;
                let (mut changed, mut total) = (0, 0);
                let mut stack = vec![output.path().to_path_buf()];
                while let Some(dir) = stack.pop() {
                    for entry in fs::read_dir(dir)? {
                        let path = entry?.path();
                        if path.is_dir() {
                            stack.push(path);
                            continue;
                        }
                        let key = path.strip_prefix(output.path())?;
                        let size = path.metadata()?.len();
                        total += size;
                        if !old.contains(key) {
                            changed += size;
                        }
                        if position.is_none() {
                            old.insert(key.to_path_buf());
                        }
                    }
                }
                println!("contentDefinedPacks={cdc} quartile={position:?} total={total} changed={changed}");
            }
        }
        Ok(())
    }
}

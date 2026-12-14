//! A bottom-up traversal contracts leaf interiors, then parent interiors.
//! Each cell dies once its shortcuts have been passed to the next level.
//! Even the top overlay is built one source slice at a time.
use crate::{
    encode::{Binary, Bucket},
    extract::{Edge, Graph, Point},
    profile::{Limit, Table},
};
use anyhow::{ensure, Result};
use std::ops::Range;

mod cache;
pub(crate) use cache::PartitionCache;
pub use cache::{PartitionStats, PARTITION_BYTES_PER_PROFILE};

pub(crate) struct Layout {
    pub leaves: Vec<Range<usize>>,
    pub widths: Vec<usize>,
    pub fanout: usize,
    pub row: Vec<u32>,
    pub edge_ids: Vec<u32>,
    lca: Vec<u8>,
    max_lca: Vec<u8>,
}
pub(crate) fn bounds(points: impl Iterator<Item = Point>) -> [i32; 4] {
    let mut b = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
    for [lat, lon] in points {
        b[0] = b[0].min(lat);
        b[1] = b[1].min(lon);
        b[2] = b[2].max(lat);
        b[3] = b[3].max(lon);
    }
    b
}
fn partition(
    nodes: &[Point],
    perm: &mut [u32],
    offset: usize,
    max: usize,
    leaves: &mut Vec<Range<usize>>,
) {
    if perm.len() <= max {
        perm.sort_unstable_by_key(|&id| (nodes[id as usize], id));
        leaves.push(offset..offset + perm.len());
        return;
    }
    let [s, w, n, e] = bounds(perm.iter().map(|&i| nodes[i as usize]));
    let cos = ((s as f64 + n as f64) * 5e-8).to_radians().cos().max(0.05);
    let dim = usize::from((n as f64 - s as f64) < (e as f64 - w as f64) * cos);
    let at = |v: u32| nodes[v as usize][dim];
    let mid = perm.len() / 2;
    // Identical tie splitting to the original KD layout. Co-located copies
    // of an intersection get laid out together at the next recursion.
    let (mut lo, mut hi) = (0, perm.len());
    while lo + 1 < hi {
        let pivot = at(perm[(lo + hi - 1) / 2]);
        let (mut i, mut j) = (lo, hi);
        while i < j {
            while at(perm[i]) < pivot {
                i += 1
            }
            while at(perm[j - 1]) > pivot {
                j -= 1
            }
            if i < j {
                perm.swap(i, j - 1);
                i += 1;
                j -= 1;
            }
        }
        if mid < j {
            hi = j
        } else if mid >= i {
            lo = i
        } else {
            break;
        }
    }
    let (a, b) = perm.split_at_mut(mid);
    partition(nodes, a, offset, max, leaves);
    partition(nodes, b, offset + mid, max, leaves);
}
impl Layout {
    pub fn new(g: &mut Graph, max: usize, fanout: usize, top: usize) -> Self {
        let n = g.nodes.len();
        let mut perm: Vec<_> = (0..n as u32).collect();
        let mut leaves = Vec::new();
        partition(&g.nodes, &mut perm, 0, max, &mut leaves);
        let mut ids = vec![0; n];
        for (i, &v) in perm.iter().enumerate() {
            ids[v as usize] = i as u32
        }
        g.nodes = perm.into_iter().map(|id| g.nodes[id as usize]).collect();
        let mut row = vec![0; n + 1];
        for e in &mut g.edges {
            e.from = ids[e.from as usize];
            e.to = ids[e.to as usize];
            row[e.from as usize] += 1;
        }
        for i in 1..=n {
            row[i] += row[i - 1]
        }
        for (i, r) in leaves.iter().enumerate() {
            ids[r.clone()].fill(i as u32)
        }
        let desired = n.div_ceil(128 * 1024).max(top);
        let mut cells = leaves.len();
        let mut widths = vec![1];
        while cells > top {
            let next = cells.div_ceil(fanout);
            if desired > top && next < desired {
                break;
            }
            cells = next;
            widths.push(widths.last().unwrap() * fanout);
        }
        let mut edge_ids = vec![0; g.edges.len()];
        let mut max_lca = vec![0; n];
        let mut lca = vec![0; g.edges.len()];
        for (i, e) in g.edges.iter().enumerate().rev() {
            let (u, v) = (e.from as usize, e.to as usize);
            row[u] -= 1;
            edge_ids[row[u] as usize] = i as u32;
            let level = widths
                .iter()
                .position(|&w| ids[u] as usize / w == ids[v] as usize / w)
                .unwrap_or(widths.len()) as u8;
            max_lca[u] = max_lca[u].max(level);
            max_lca[v] = max_lca[v].max(level);
            lca[i] = level;
        }
        Self {
            leaves,
            widths,
            fanout,
            row,
            edge_ids,
            lca,
            max_lca,
        }
    }
    pub fn range(&self, leaf: usize) -> Range<usize> {
        let r = &self.leaves[leaf];
        self.row[r.start] as usize..self.row[r.end] as usize
    }
    pub fn top_cells(&self) -> usize {
        self.leaves.len().div_ceil(*self.widths.last().unwrap())
    }
}

#[derive(Clone, Copy)]
struct Arc {
    from: u32,
    to: u32,
    weight: u32,
    limit: u32,
    flags: u8,
    shortcut: bool,
}
impl Arc {
    fn edge(g: &Graph, e: &Edge, bucket: &Bucket) -> Self {
        let r = g.road(e);
        let weight = if e.ban != 0 && bucket.banned[e.ban as usize - 1] {
            0x3fff_ffff
        } else {
            let factor = bucket.factors[r.class as usize];
            ((e.weight as u64 * factor as u64 + 500) / 1000).clamp(1, u32::MAX as u64) as u32
        };
        Self {
            from: e.from,
            to: e.to,
            weight,
            limit: r.limit,
            flags: r.flags,
            shortcut: false,
        }
    }
    fn encode(&self, buf: &mut Vec<u8>) {
        buf.z(self.to as i64 - self.from as i64);
        buf.v(self.weight as u64 * 2 + self.shortcut as u64);
        buf.v(self.limit);
        buf.v(self.flags);
    }
}

struct Cell {
    globals: Vec<u32>,
    border: Vec<u32>,
    rows: Vec<usize>,
    arcs: Vec<Arc>,
}
impl Cell {
    fn contract(&self, limits: &mut Table<Limit>) -> Result<Vec<Arc>> {
        if self.globals.len() >= 4096 {
            self.shortcuts::<Radix>(limits)
        } else {
            self.shortcuts::<MinHeap>(limits)
        }
    }
    fn encode(&self, level: usize, id: usize) -> Vec<u8> {
        let mut buf = b"RFRO".to_vec();
        buf.v(3u32);
        buf.v(level);
        buf.v(id);
        buf.v(self.globals.len());
        let mut last = 0;
        for &node in &self.globals {
            buf.v(node - last);
            last = node;
        }
        buf.v(self.arcs.len());
        for range in self.rows.windows(2) {
            buf.v(range[1] - range[0]);
            for edge in &self.arcs[range[0]..range[1]] {
                edge.encode(&mut buf)
            }
        }
        buf
    }
    fn shortcuts<Q: Queue>(&self, limits: &mut Table<Limit>) -> Result<Vec<Arc>> {
        if self.border.len() < 2 {
            return Ok(vec![]);
        }
        let mut heap = Q::default();
        let mut paths = vec![Path::default(); self.globals.len()];
        let mut border = vec![false; paths.len()];
        for &b in &self.border {
            border[b as usize] = true
        }
        let mut out = Vec::new();
        for (i, &src) in self.border.iter().enumerate() {
            let stamp = i as u32 + 1;
            paths[src as usize] = Path {
                stamp,
                ..Default::default()
            };
            heap.clear();
            heap.push((0, src));
            let mut left = self.border.len() - 1;
            while let Some((dist, v)) = heap.pop() {
                let u = v as usize;
                let p = paths[u];
                if dist != p.dist {
                    continue;
                }
                let through = v != src && border[u];
                if through {
                    left -= 1;
                    if left == 0 {
                        break;
                    }
                }
                let witness = p.witnessed || through;
                for edge in &self.arcs[self.rows[u]..self.rows[u + 1]] {
                    let next = dist + edge.weight as u64;
                    let old = &mut paths[edge.to as usize];
                    if old.stamp != stamp || next < old.dist {
                        let mut physical = p.limits;
                        if edge.limit != 0 {
                            for (x, y) in physical
                                .iter_mut()
                                .zip(limits.list[edge.limit as usize - 1])
                            {
                                if *x == 0 || (y != 0 && y < *x) {
                                    *x = y
                                }
                            }
                        }
                        *old = Path {
                            stamp,
                            dist: next,
                            flags: p.flags | edge.flags,
                            limits: physical,
                            witnessed: witness,
                        };
                        heap.push((next, edge.to));
                    } else if next == old.dist && witness {
                        old.witnessed = true
                    }
                }
            }
            for &dst in &self.border {
                let p = paths[dst as usize];
                if src != dst && p.stamp == stamp && !p.witnessed {
                    out.push(Arc {
                        from: self.globals[src as usize],
                        to: self.globals[dst as usize],
                        weight: p.dist.min(0x3fff_ffff) as u32,
                        limit: limits.id(p.limits),
                        flags: p.flags,
                        shortcut: true,
                    });
                }
            }
        }
        Ok(out)
    }
}

pub(crate) struct Hierarchy<'a> {
    pub g: &'a Graph,
    pub layout: &'a Layout,
    pub bucket: &'a Bucket,
    pub limits: &'a mut Table<Limit>,
    pub locals: &'a mut [u32],
    pub reuse: Option<&'a mut PartitionCache>,
}
impl Hierarchy<'_> {
    fn visit(
        &mut self,
        level: usize,
        id: usize,
        emit: &mut impl FnMut(usize, usize, Vec<u8>) -> Result<()>,
    ) -> Result<Vec<Arc>> {
        let l = self.layout;
        let first = id * l.widths[level];
        let end = (first + l.widths[level]).min(l.leaves.len());
        let mut edges = Vec::new();
        if level > 0 {
            let child_count = l.leaves.len().div_ceil(l.widths[level - 1]);
            for child in id * l.fanout..((id + 1) * l.fanout).min(child_count) {
                edges.extend(self.visit(level - 1, child, emit)?);
            }
        }
        let mut globals = Vec::new();
        let mut border = Vec::new();
        let mut rows = Vec::new();
        for u in l.leaves[first].start..l.leaves[end - 1].end {
            let max = l.max_lca[u] as usize;
            if max < level {
                continue;
            }
            self.locals[u] = globals.len() as u32;
            if max > level {
                border.push(globals.len() as u32)
            }
            globals.push(u as u32);
            for &index in &l.edge_ids[l.row[u] as usize..l.row[u + 1] as usize] {
                if l.lca[index as usize] as usize == level {
                    edges.push(Arc::edge(
                        self.g,
                        &self.g.edges[index as usize],
                        self.bucket,
                    ))
                }
            }
        }
        // Stable by source. On equal paths, shortcut witness order affects
        // both the inherited vehicle dimensions and toll flags.
        if level > 0 {
            edges.sort_by_key(|a| a.from)
        }
        rows.resize(globals.len() + 1, 0usize);
        for arc in &mut edges {
            arc.from = self.locals[arc.from as usize];
            arc.to = self.locals[arc.to as usize];
            rows[arc.from as usize + 1] += 1;
        }
        for i in 1..rows.len() {
            rows[i] += rows[i - 1]
        }
        let cell = Cell {
            globals,
            border,
            rows,
            arcs: edges,
        };
        if level > 0 {
            emit(level, id, cell.encode(level, id))?
        }
        if let Some(cache) = self.reuse.as_deref_mut() {
            cache.contract(&cell, self.locals, self.limits)
        } else {
            cell.contract(self.limits)
        }
    }

    pub(crate) fn slice(
        &mut self,
        id: usize,
        mut emit: impl FnMut(usize, usize, Vec<u8>) -> Result<()>,
    ) -> Result<Vec<u8>> {
        let l = self.layout;
        let level = l.widths.len();
        let mut edges = self.visit(level - 1, id, &mut emit)?;
        let w = l.widths[level - 1];
        let end = ((id + 1) * w).min(l.leaves.len());
        for i in l.leaves[id * w].start..l.leaves[end - 1].end {
            if (l.max_lca[i] as usize) < level {
                continue;
            }
            for &e in &l.edge_ids[l.row[i] as usize..l.row[i + 1] as usize] {
                if l.lca[e as usize] as usize == level {
                    edges.push(Arc::edge(self.g, &self.g.edges[e as usize], self.bucket))
                }
            }
        }
        edges.sort_by_key(|a| a.from);
        let mut buf = b"RFTS".to_vec();
        buf.v(1u8);
        buf.v(level);
        buf.v(id);
        let chunks = || edges.chunk_by(|a, b| a.from == b.from);
        buf.v(chunks().count());
        buf.v(edges.len());
        let mut last = 0;
        for row in chunks() {
            let node = row[0].from;
            ensure!(node >= last, "Invalid top slice order");
            buf.v(node - last);
            buf.v(row.len());
            last = node;
            for edge in row {
                edge.encode(&mut buf)
            }
        }
        Ok(buf)
    }
}
type Entry = (u64, u32);
trait Queue: Default {
    fn clear(&mut self);
    fn push(&mut self, item: Entry);
    fn pop(&mut self) -> Option<Entry>;
}
#[derive(Default)]
struct MinHeap(Vec<Entry>);
impl Queue for MinHeap {
    fn clear(&mut self) {
        self.0.clear()
    }
    fn push(&mut self, item: Entry) {
        let mut i = self.0.len();
        self.0.push(item);
        while i > 0 {
            let p = (i - 1) / 2;
            if self.0[p].0 <= item.0 {
                break;
            }
            self.0[i] = self.0[p];
            i = p;
        }
        self.0[i] = item;
    }
    fn pop(&mut self) -> Option<Entry> {
        let root = *self.0.first()?;
        let last = self.0.pop()?;
        if !self.0.is_empty() {
            let mut i = 0;
            while 2 * i + 1 < self.0.len() {
                let mut c = i * 2 + 1;
                if c + 1 < self.0.len() && self.0[c + 1].0 < self.0[c].0 {
                    c += 1
                }
                if self.0[c].0 >= last.0 {
                    break;
                }
                self.0[i] = self.0[c];
                i = c;
            }
            self.0[i] = last;
        }
        Some(root)
    }
}

struct Radix {
    buckets: [Vec<Entry>; 65],
    last: u64,
}
impl Default for Radix {
    fn default() -> Self {
        Self {
            buckets: std::array::from_fn(|_| Vec::new()),
            last: 0,
        }
    }
}
impl Queue for Radix {
    fn clear(&mut self) {
        self.last = 0;
        for q in &mut self.buckets {
            q.clear()
        }
    }
    fn push(&mut self, x: Entry) {
        let i = 64 - (x.0 ^ self.last).leading_zeros() as usize;
        self.buckets[i].push(x);
    }
    fn pop(&mut self) -> Option<Entry> {
        if self.buckets[0].is_empty() {
            let k = self.buckets.iter().position(|b| !b.is_empty())?;
            let mut queue = std::mem::take(&mut self.buckets[k]);
            self.last = queue.iter().map(|x| x.0).min()?;
            for x in queue.drain(..) {
                self.push(x)
            }
            self.buckets[k] = queue;
        }
        self.buckets[0].pop()
    }
}
#[derive(Clone, Copy, Default)]
struct Path {
    dist: u64,
    limits: [u32; 4],
    flags: u8,
    witnessed: bool,
    stamp: u32,
}

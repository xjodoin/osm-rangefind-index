//! A bottom-up traversal contracts leaf interiors, then parent interiors.
//! Each cell dies once its shortcuts have been passed to the next level.
//! Even the top overlay is built one source slice at a time.
use crate::{
    encode::{Binary, Bucket},
    extract::{Edge, Graph, Point},
    profile::{Limit, Table},
};
use anyhow::{ensure, Result};
use rayon::prelude::*;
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
fn grid_split(nodes: &[Point], perm: &mut [u32], dim: usize, max: usize) -> usize {
    let n = perm.len();
    let mid = n / 2;
    let half_capacity = n.div_ceil(max).next_power_of_two() / 2 * max;
    let lo = (mid - n / 16).max(n - half_capacity);
    let hi = n - lo;
    let key = |&id: &u32| {
        let p = nodes[id as usize];
        (p[dim], p[1 - dim], id)
    };
    // Outside the band the two nth selections have already separated
    // the points. The full ordering also breaks ties independently of the
    // traversal order, including turn-expanded copies of an intersection.
    let (_, lower, rest) = perm.select_nth_unstable_by_key(lo - 1, key);
    let (band, upper, _) = rest.select_nth_unstable_by_key(hi - lo, key);
    let lower = key(lower);
    let upper = key(upper);
    if lower.0 == upper.0 && lower.1 == upper.1 {
        // All points here coincide. A positional split is unavoidable.
        if !band.is_empty() {
            band.select_nth_unstable_by_key(mid - lo, key);
        }
        return mid;
    }
    let axis = if lower.0 == upper.0 { 1 - dim } else { dim };
    let coord = |id: u32| (nodes[id as usize][axis] as u32) ^ (1 << 31);
    let low = coord(lower.2);
    let high = coord(upper.2);
    // The highest differing bit picks the coarsest power-of-two boundary
    // in (low, high]. Flip the sign bit to preserve signed ordering.
    let bit = 1 << (31 - (low ^ high).leading_zeros());
    let cut = high & !(bit - 1);
    let mut left = 0;
    for i in 0..band.len() {
        if coord(band[i]) < cut {
            band.swap(left, i);
            left += 1;
        }
    }
    lo + left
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
    // Use a geographic cut within a bounded band around the median. Exact
    // median ranks shift on almost every insertion, cascading through
    // otherwise untouched subtrees. A dyadic grid line stays put until a
    // quantile crosses it. Limit the band to remaining space in the two
    // subtrees so neither half requires an extra level to meet the cap.
    let mid = grid_split(nodes, perm, dim, max);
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
        Self::ordered(g, perm, leaves, fanout, top)
    }
    pub(crate) fn ordered(
        g: &mut Graph,
        perm: Vec<u32>,
        leaves: Vec<Range<usize>>,
        fanout: usize,
        top: usize,
    ) -> Self {
        let n = g.nodes.len();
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

// Predict consecutive shortcut rows without sorting arcs. A bounded
// direct-mapped table works for both global and local target IDs.
// Collisions only affect compression, as every residual is exact.
struct Predictor(Vec<u32>);
impl Predictor {
    fn new(compact: bool) -> Self {
        Self(if compact { vec![0; 4096] } else { vec![] })
    }
    fn row(&mut self, buf: &mut Vec<u8>, edges: &[Arc]) {
        let mut last = edges.first().map_or(0, |e| e.from);
        let mut previous_delta = 0;
        for e in edges {
            if self.0.is_empty() {
                e.encode(buf);
                continue;
            }
            buf.z(e.to as i64 - last as i64);
            last = e.to;
            let prior = &mut self.0[e.to as usize & 4095];
            let delta = e.weight as i64 - *prior as i64;
            buf.z(delta - previous_delta);
            previous_delta = delta;
            *prior = e.weight;
            buf.v((u32::from(e.flags) << 2) | ((e.limit != 0) as u32) << 1 | e.shortcut as u32);
            if e.limit != 0 {
                buf.v(e.limit);
            }
        }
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
    fn encode(&self, level: usize, id: usize, compact: bool) -> Vec<u8> {
        let mut buf = b"RFRO".to_vec();
        buf.v(if compact { 4 } else { 3 });
        let mut predictor = Predictor::new(compact);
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
            predictor.row(&mut buf, &self.arcs[range[0]..range[1]]);
        }
        buf
    }
    fn shortcuts<Q: Queue>(&self, limits: &mut Table<Limit>) -> Result<Vec<Arc>> {
        if self.border.len() < 2 {
            return Ok(vec![]);
        }
        let mut border = vec![false; self.globals.len()];
        for &b in &self.border {
            border[b as usize] = true
        }
        type Shortcut = (u32, u32, u32, Limit, u8);
        let run_one = |src: u32,
                       stamp: u32,
                       heap: &mut Q,
                       paths: &mut [Path],
                       limit_list: &[Limit]|
         -> Vec<Shortcut> {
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
                            for (x, y) in
                                physical.iter_mut().zip(limit_list[edge.limit as usize - 1])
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
            let mut found = Vec::new();
            for &dst in &self.border {
                let p = paths[dst as usize];
                if src != dst && p.stamp == stamp && !p.witnessed {
                    found.push((
                        self.globals[src as usize],
                        self.globals[dst as usize],
                        p.dist.min(0x3fff_ffff) as u32,
                        p.limits,
                        p.flags,
                    ));
                }
            }
            found
        };
        let mut out = Vec::new();
        if self.border.len() >= 8 {
            let limit_list = limits.list.as_slice();
            let results: Vec<Vec<Shortcut>> = self
                .border
                .par_iter()
                .map_init(
                    || (Q::default(), vec![Path::default(); self.globals.len()]),
                    |(heap, paths), &src| {
                        for p in paths.iter_mut() {
                            p.stamp = 0;
                        }
                        run_one(src, 1, heap, paths, limit_list)
                    },
                )
                .collect();
            for batch in results {
                for (from, to, weight, physical, flags) in batch {
                    out.push(Arc {
                        from,
                        to,
                        weight,
                        limit: limits.id(physical),
                        flags,
                        shortcut: true,
                    });
                }
            }
        } else {
            let mut heap = Q::default();
            let mut paths = vec![Path::default(); self.globals.len()];
            for (i, &src) in self.border.iter().enumerate() {
                let batch = run_one(src, i as u32 + 1, &mut heap, &mut paths, &limits.list);
                for (from, to, weight, physical, flags) in batch {
                    out.push(Arc {
                        from,
                        to,
                        weight,
                        limit: limits.id(physical),
                        flags,
                        shortcut: true,
                    });
                }
            }
        }
        Ok(out)
    }
}

pub(crate) struct Hierarchy<'a> {
    pub compact: bool,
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
            emit(level, id, cell.encode(level, id, self.compact))?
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
        buf.v(if self.compact { 2 } else { 1 });
        let mut predictor = Predictor::new(self.compact);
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
            predictor.row(&mut buf, row);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spatial_splits_handle_ties_and_capacity_boundaries_in_any_input_order() {
        for count in [65, 127, 128, 129, 1000, 1024, 1025] {
            for nodes in [
                vec![[0, 0]; count],
                (0..count as i32).map(|i| [0, i % 9 - 4]).collect(),
                (0..count as i32)
                    .map(|i| [i % 7, if i % 2 == 1 { i32::MAX } else { i32::MIN }])
                    .collect(),
            ] {
                let split = |mut perm: Vec<u32>| {
                    let mut leaves = Vec::new();
                    partition(&nodes, &mut perm, 0, 64, &mut leaves);
                    assert!(leaves.iter().all(|r| (1..=64).contains(&r.len())));
                    assert_eq!(
                        leaves.iter().cloned().flatten().collect::<Vec<_>>(),
                        (0..count).collect::<Vec<_>>()
                    );
                    (perm, leaves)
                };
                let ids = 0..count as u32;
                assert_eq!(split(ids.clone().collect()), split(ids.rev().collect()));
            }
        }
    }
}

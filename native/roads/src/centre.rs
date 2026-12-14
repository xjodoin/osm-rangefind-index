//! Model across-road movements at marked centre turn lanes. Only join
//! opposite one-way carriageways with the same name and a real side road.
use crate::{
    extract::{meters, Edge, Graph, Point, Segment},
    profile::Road,
};
use anyhow::Result;
use std::collections::{BTreeMap, HashMap};

const CELL: i32 = 4000;
const UNIT: f64 = 6371008.7714 * std::f64::consts::PI / 180. / 1e7;

struct Cut {
    seg: usize,
    along: f64,
    node: u32,
    crossing: usize,
}
struct Crossing {
    from: u32,
    to: u32,
    distance: f64,
    like: u32,
}
struct Section {
    points: Vec<Point>,
    distance: Vec<f64>,
}

fn new_segment(g: &mut Graph, mut s: Segment, points: &[Point], distance: f64) -> Result<u32> {
    s.geom_start = g.geometry.len().try_into()?;
    if s.reverse {
        g.geometry.extend(points.iter().rev())
    } else {
        g.geometry.extend(points)
    }
    s.geom_end = g.geometry.len().try_into()?;
    s.dm = (distance * 10.).round().max(1.) as u32;
    let id = g.segments.len().try_into()?;
    g.segments.push(s);
    Ok(id)
}
fn split(
    g: &mut Graph,
    way_ids: &mut Vec<i64>,
    e: Edge,
    section: &Section,
    cuts: &[Cut],
) -> Result<()> {
    let original = g.segments[e.segment as usize];
    let total = section.distance.last().copied().unwrap_or(1.).max(0.001);
    let mut start = 0;
    let mut from = e.from;
    for i in 0..=cuts.len() {
        let last = i == cuts.len();
        let (to, end) = if last {
            (e.to, section.points.len())
        } else {
            (cuts[i].node, cuts[i].seg + 1)
        };
        let mut piece = Vec::new();
        if i > 0 {
            piece.push(g.nodes[from as usize])
        }
        piece.extend_from_slice(&section.points[start..end]);
        if !last {
            piece.push(g.nodes[to as usize])
        }
        let mut seg = original;
        if !last {
            let mut road = g.roads[seg.road as usize];
            road.lane = [0, 0];
            road.panel = [0, 0];
            way_ids.push(way_ids[seg.road as usize]);
            seg.road = g.roads.len().try_into()?;
            g.roads.push(road);
        }
        let pos = (original.junction / 8) as usize;
        let kind = original.junction % 8;
        seg.junction = if kind != 0 && (start..end).contains(&pos) {
            ((pos - start + usize::from(i > 0)) as u32) * 8 + kind
        } else {
            0
        };
        let distance = piece.windows(2).map(|p| meters(p[0], p[1])).sum();
        let segment = new_segment(g, seg, &piece, distance)?;
        let weight = (e.weight as f64 * (distance / total)).round().max(1.) as u32;
        g.edges.push(Edge {
            from,
            to,
            weight,
            segment,
            ..e
        });
        from = to;
        start = end;
    }
    Ok(())
}

pub(crate) fn connect(g: &mut Graph, way_ids: &mut Vec<i64>) -> Result<()> {
    if !g.roads.iter().any(|r| r.centre) {
        return Ok(());
    }
    let mut sections = HashMap::new();
    let mut endpoints = BTreeMap::new();
    let mut grid: HashMap<(i32, i32), Vec<(usize, usize)>> = HashMap::new();
    for (i, e) in g.edges.iter().enumerate() {
        let road = g.road(e);
        if !road.centre || road.name == 0 {
            continue;
        }
        let s = &g.segments[e.segment as usize];
        let mut points = g.points(s).to_vec();
        if s.reverse {
            points.reverse()
        }
        let mut distance = vec![0.];
        for (j, pair) in points.windows(2).enumerate() {
            let (a, b) = (pair[0], pair[1]);
            distance.push(distance[j] + meters(a, b));
            let cells = |dim: usize| {
                a[dim].min(b[dim]).div_euclid(CELL)..=a[dim].max(b[dim]).div_euclid(CELL)
            };
            // Avoid pathological grid allocation on an implausibly long
            // crossing, for instance a broken way spanning the dateline.
            if cells(0).count().saturating_mul(cells(1).count()) > 65536 {
                continue;
            }
            for x in cells(0) {
                for y in cells(1) {
                    grid.entry((x, y)).or_default().push((i, j))
                }
            }
        }
        for (node, j) in [(e.from, 0), (e.to, points.len() - 2)] {
            endpoints.entry(node).or_insert_with(|| {
                let cos = (g.nodes[node as usize][0] as f64 * 1e-7)
                    .to_radians()
                    .cos()
                    .max(0.05);
                let dy = points[j + 1][0] as f64 - points[j][0] as f64;
                let dx = (points[j + 1][1] as f64 - points[j][1] as f64) * cos;
                let len = dx.hypot(dy).max(1e-8);
                (road.name, cos, dx / len, dy / len, false)
            });
        }
        sections.insert(i, Section { points, distance });
    }
    for e in &g.edges {
        for id in [e.from, e.to] {
            if let Some(entry) = endpoints.get_mut(&id) {
                entry.4 |= entry.0 != g.road(e).name
            }
        }
    }
    let mut cuts: HashMap<usize, Vec<Cut>> = HashMap::new();
    let mut crossings = Vec::new();
    for (node, (name, cos, x, y, side)) in endpoints {
        if !side {
            continue;
        }
        let p = g.nodes[node as usize];
        let [cx, cy] = p.map(|v| v.div_euclid(CELL));
        let mut best = None;
        let mut closest = 23.;
        for ix in cx - 1..=cx + 1 {
            for iy in cy - 1..=cy + 1 {
                for &(index, j) in grid.get(&(ix, iy)).into_iter().flatten() {
                    let e = &g.edges[index];
                    if g.road(e).name != name || e.from == node || e.to == node {
                        continue;
                    }
                    let section = &sections[&index];
                    let a = section.points[j];
                    let b = section.points[j + 1];
                    let ax = (a[1] as f64 - p[1] as f64) * UNIT * cos;
                    let ay = (a[0] as f64 - p[0] as f64) * UNIT;
                    let vx = (b[1] as f64 - a[1] as f64) * UNIT * cos;
                    let vy = (b[0] as f64 - a[0] as f64) * UNIT;
                    let span = vx * vx + vy * vy;
                    if span == 0. {
                        continue;
                    }
                    let t = -(ax * vx + ay * vy) / span;
                    let length = span.sqrt();
                    if !(0.0..=1.0).contains(&t) || vy / length * y + vx / length * x > -0.5 {
                        continue;
                    }
                    let perp = (ax + t * vx).hypot(ay + t * vy);
                    if !(3.0..=22.0).contains(&perp) || perp >= closest {
                        continue;
                    }
                    let at = section.distance[j] + t * length;
                    if at < 2. || at > section.distance.last().unwrap() - 2. {
                        continue;
                    }
                    let pos = [0, 1].map(|d| {
                        (a[d] as f64 + t * (b[d] as f64 - a[d] as f64) + 0.5).floor() as i32
                    });
                    closest = perp;
                    best = Some((index, j, at, pos));
                }
            }
        }
        if let Some((index, seg, along, pos)) = best {
            let cut_node = g.nodes.len().try_into()?;
            g.nodes.push(pos);
            cuts.entry(index).or_default().push(Cut {
                seg,
                along,
                node: cut_node,
                crossing: crossings.len(),
            });
            crossings.push(Crossing {
                from: cut_node,
                to: node,
                distance: closest,
                like: g.segments[g.edges[index].segment as usize].road,
            });
        }
    }
    if cuts.is_empty() {
        return Ok(());
    }
    for list in cuts.values_mut() {
        list.sort_by(|a, b| a.along.total_cmp(&b.along));
        list.dedup_by(|current, previous| {
            if current.along - previous.along >= 2. {
                return false;
            }
            crossings[current.crossing].from = previous.node;
            true
        });
    }
    let old = std::mem::take(&mut g.edges);
    g.edges.reserve(old.len() + 3 * crossings.len());
    for (i, e) in old.into_iter().enumerate() {
        if let Some(list) = cuts.get(&i) {
            split(g, way_ids, e, &sections[&i], list)?
        } else {
            g.edges.push(e)
        }
    }
    for c in crossings {
        let original = g.roads[c.like as usize];
        let road = g.roads.len().try_into()?;
        g.roads.push(Road {
            name: original.name,
            class: original.class,
            posted: original.posted,
            ..Default::default()
        });
        way_ids.push(0);
        let weight = 50 + (c.distance * 36. / 20.).round().max(1.) as u32;
        for (from, to) in [(c.from, c.to), (c.to, c.from)] {
            let points = [g.nodes[from as usize], g.nodes[to as usize]];
            let segment = new_segment(
                g,
                Segment {
                    road,
                    geom_start: 0,
                    geom_end: 0,
                    junction: 0,
                    dm: 0,
                    reverse: false,
                },
                &points,
                c.distance,
            )?;
            g.edges.push(Edge {
                from,
                to,
                weight,
                segment,
                ban: 0,
                reach: 0,
                sign: 0,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn split_preserves_limit_toll_and_final_lane_sign() -> Result<()> {
        let points = vec![[0, 0], [10000, 0]];
        let mut g = Graph {
            nodes: vec![points[0], points[1], [5000, 0]],
            geometry: points.clone(),
            roads: vec![Road {
                limit: 7,
                toll: 6,
                lane: [1, 0],
                panel: [3, 0],
                ..Default::default()
            }],
            segments: vec![Segment {
                road: 0,
                geom_start: 0,
                geom_end: 2,
                reverse: false,
                dm: 1112,
                junction: 9,
            }],
            ..Graph::default()
        };
        let edge = Edge {
            from: 0,
            to: 1,
            weight: 100,
            segment: 0,
            ban: 0,
            reach: 0,
            sign: 0,
        };
        let section = Section {
            points,
            distance: vec![0., 111.2],
        };
        let mut ids = vec![99];
        split(
            &mut g,
            &mut ids,
            edge,
            &section,
            &[Cut {
                seg: 0,
                along: 55.6,
                node: 2,
                crossing: 0,
            }],
        )?;
        assert_eq!(g.edges.len(), 2);
        assert_eq!(ids, [99, 99]);
        for e in &g.edges {
            assert_eq!((g.road(e).limit, g.road(e).toll, e.weight), (7, 6, 50));
        }
        assert_eq!(g.road(&g.edges[0]).panel, [0, 0]);
        assert_eq!(g.road(&g.edges[1]).panel, [3, 0]);
        Ok(())
    }
}

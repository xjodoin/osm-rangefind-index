use crate::source::{Kind, Reader};
use crate::{profile::*, turns};
use anyhow::{ensure, Result};
use rustc_hash::FxHashMap as HashMap;
use serde_json::Value;
use std::collections::BTreeMap;
pub(crate) type Point = [i32; 2];
pub(crate) const NONE: u32 = u32::MAX;

#[derive(Clone, Copy)]
pub(crate) struct Edge {
    pub from: u32,
    pub to: u32,
    pub weight: u32,
    pub segment: u32,
    pub ban: u32,
    pub reach: u32,
    pub sign: u32,
}
#[derive(Clone, Copy)]
pub(crate) struct Segment {
    pub road: u32,
    pub geom_start: u32,
    pub geom_end: u32,
    pub reverse: bool,
    pub dm: u32,
    pub junction: u32,
}
#[derive(Default)]
pub(crate) struct Graph {
    pub nodes: Vec<Point>,
    pub edges: Vec<Edge>,
    pub segments: Vec<Segment>,
    pub geometry: Vec<Point>,
    pub roads: Vec<Road>,
    pub tables: Tables,
    pub portals: BTreeMap<String, Vec<(i64, Point)>>,
}
impl Graph {
    pub fn road(&self, e: &Edge) -> &Road {
        &self.roads[self.segments[e.segment as usize].road as usize]
    }
    pub fn points(&self, s: &Segment) -> &[Point] {
        &self.geometry[s.geom_start as usize..s.geom_end as usize]
    }
}
struct Way {
    id: i64,
    end: usize,
}
#[derive(Clone, Copy, Default)]
struct Node {
    point: Point,
    kind: [u8; 2],
    penalty: [u8; 2],
    found: bool,
    blocked: bool,
    index: u32,
}
pub(crate) fn meters(a: Point, b: Point) -> f64 {
    let rad = std::f64::consts::PI / 180. / 1e7;
    let lat = (b[0] as f64 - a[0] as f64) * rad;
    let lon = (b[1] as f64 - a[1] as f64) * rad;
    let h = (lat / 2.).sin().powi(2)
        + (a[0] as f64 * rad).cos() * (b[0] as f64 * rad).cos() * (lon / 2.).sin().powi(2);
    2. * 6371008.7714 * h.sqrt().min(1.).asin()
}

// Signals on both sides of a physically divided crossing represent one delay.
fn merge_penalties(nodes: &mut [Node], d: usize) {
    let mut order: Vec<usize> = (0..nodes.len())
        .filter(|&i| nodes[i].penalty[d] > 0)
        .collect();
    order.sort_unstable_by_key(|&i| (std::cmp::Reverse(nodes[i].penalty[d]), i));
    let mut grid: HashMap<(i32, i32), Vec<Point>> = HashMap::default();
    for i in order {
        let p = nodes[i].point;
        let (x, y) = (p[0].div_euclid(5000), p[1].div_euclid(5000));
        if (x - 1..=x + 1).any(|cx| {
            (y - 1..=y + 1).any(|cy| {
                grid.get(&(cx, cy))
                    .is_some_and(|v| v.iter().any(|&q| meters(p, q) < 45.))
            })
        }) {
            nodes[i].penalty[d] = 0;
        } else {
            grid.entry((x, y)).or_default().push(p);
        }
    }
}
fn add_segment(
    g: &mut Graph,
    road: u32,
    path: &[Node],
    exits: &HashMap<u32, String>,
) -> Result<()> {
    let a = path[0].index;
    let b = path[path.len() - 1].index;
    let distance: f64 = path
        .windows(2)
        .map(|p| meters(p[0].point, p[1].point))
        .sum();
    if a == b && distance < 0.01 {
        return Ok(());
    }
    let r = g.roads[road as usize];
    let start = u32::try_from(g.geometry.len())?;
    g.geometry.extend(path.iter().map(|v| v.point));
    let end = u32::try_from(g.geometry.len())?;
    for d in 0..=1 {
        if (d == 0 && r.one < 0) || (d == 1 && r.one > 0) {
            continue;
        }
        let (from, to) = if d == 0 { (a, b) } else { (b, a) };
        let mut penalty = 0;
        let mut junction = 0;
        let mut best = 0;
        const PRIORITY: [u8; 7] = [0, 6, 5, 2, 4, 1, 3];
        for (i, node) in path.iter().enumerate() {
            if (d == 0 && i == 0) || (d == 1 && i == path.len() - 1) {
                continue;
            }
            penalty += node.penalty[d] as u32;
            let rank = PRIORITY[node.kind[d] as usize];
            let endpoint = (d == 0 && i == path.len() - 1) || (d == 1 && i == 0);
            if rank > best || (rank > 0 && rank == best && endpoint) {
                best = rank;
                // Endpoint markers on reverse arcs use position zero in RFRC.
                let pos = if d == 0 || endpoint {
                    i
                } else {
                    path.len() - 1 - i
                };
                junction = (pos as u32) * 8 + node.kind[d] as u32;
            }
        }
        let mut sign = r.sign[d];
        if let Some(code) = exits.get(&from) {
            let mut fields = if sign == 0 {
                Default::default()
            } else {
                g.tables.signs.list[sign as usize - 1].clone()
            };
            if fields[1] != *code {
                fields[4].clear()
            }
            fields[1] = code.clone();
            sign = g.tables.signs.id(fields)
        }
        let weight = ((distance / ((r.speed[d] * 1000.) / 3600.) * 10.).round() as u32)
            .checked_add(penalty + r.wait as u32)
            .ok_or_else(|| anyhow::anyhow!("Road weight overflow"))?
            .max(1);
        g.edges.push(Edge {
            from,
            to,
            weight,
            segment: u32::try_from(g.segments.len())?,
            ban: 0,
            sign,
            reach: 0,
        });
        g.segments.push(Segment {
            road,
            geom_start: start,
            geom_end: end,
            reverse: d != 0,
            dm: (distance * 10.).round().max(1.) as u32,
            junction,
        });
    }
    Ok(())
}

fn add_portals(graph: &mut Graph, ids: &[i64], nodes: &[Node], config: &Value) -> Result<()> {
    for region in config["portalRegions"].as_array().into_iter().flatten() {
        let id = region["id"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("Missing portal id"))?;
        let [s, w, n, e]: [f64; 4] = serde_json::from_value(region["bbox"].clone())?;
        ensure!(
            !id.is_empty() && !graph.portals.contains_key(id),
            "Missing or duplicate portal region {id}"
        );
        ensure!(
            s >= -90. && n <= 90. && n >= s && w.abs() <= 180. && e.abs() <= 180.,
            "Invalid portal bbox for {id}"
        );
        let list = graph.portals.entry(id.to_owned()).or_default();
        for (&id, node) in ids.iter().zip(nodes) {
            if node.index == NONE {
                continue;
            }
            let [lat, lon] = node.point.map(|v| v as f64 / 1e7);
            if lat >= s
                && lat <= n
                && if w <= e {
                    lon >= w && lon <= e
                } else {
                    lon >= w || lon <= e
                }
            {
                ensure!(
                    (1..=9007199254740991).contains(&id),
                    "Unsupported portal id"
                );
                list.push((id, node.point));
            }
        }
    }
    Ok(())
}

pub(crate) fn extract(reader: &mut Reader, mode: &str, config: &Value) -> Result<Graph> {
    let mut g = Graph::default();
    let mut refs = Vec::new();
    let mut junctions = Vec::new();
    let mut ways = Vec::new();
    let mut rules = Vec::new();
    let mut routes: HashMap<i64, Vec<(String, String)>> = HashMap::default();
    // First pass retains compact way attributes, node ids and relations.

    reader.ways(|kind, id, links, t| {
        match kind {
            Kind::Way => {
                let Some(road) = road(t, mode, &mut g.tables) else {
                    return Ok(());
                };
                if links.len() < 2 {
                    return Ok(());
                }
                refs.extend_from_slice(links);
                junctions.push(links[0]);
                junctions.push(links[links.len() - 1]);
                ways.push(Way {
                    id,
                    end: refs.len(),
                });
                g.roads.push(road);
            }
            Kind::Route => {
                for &member in links {
                    let entries = routes.entry(member).or_default();
                    if entries.len() < 4 && entries.iter().all(|(r, _)| r != get(t, "ref")) {
                        entries.push((get(t, "ref").into(), get(t, "network").into()))
                    }
                }
            }
            Kind::Turn => {
                if mode != "car" && get(t, "type") == "restriction" {
                    return Ok(());
                }
                let mut rule = turns::Relation::default();
                rule.from = links[0];
                rule.to = links[1];
                rule.via = links[2];
                rule.chain.extend_from_slice(&links[3..]);
                if rule.from != 0 && rule.to != 0 && rule.parse(t, &mut g.tables) {
                    if rule.via != 0 {
                        junctions.push(rule.via)
                    }
                    rules.push(rule);
                }
            }
        }
        Ok(())
    })?;
    ensure!(ways.len() < u32::MAX as usize, "Road count overflow");
    for (i, way) in ways.iter().enumerate() {
        let Some(refs) = routes.get(&way.id) else {
            continue;
        };
        for sign in &mut g.roads[i].sign {
            let mut s: Sign = if *sign == 0 {
                Default::default()
            } else {
                g.tables.signs.list[*sign as usize - 1].clone()
            };
            (s[0], s[4]) = merge_refs(&s[0], refs);
            *sign = g.tables.signs.id(s);
        }
    }
    drop(routes);
    // Every repeated ref is an intersection, including a way crossing itself.
    let mut ids = refs.clone();
    ids.sort_unstable();
    junctions.extend(ids.windows(2).filter(|s| s[0] == s[1]).map(|s| s[0]));
    ids.dedup();
    junctions.sort_unstable();
    junctions.dedup();
    let mut nodes = vec![
        Node {
            index: NONE,
            ..Default::default()
        };
        ids.len()
    ];
    let mut exit_refs = HashMap::default();
    let mut current = 0;
    let mut previous = i64::MIN;

    reader.nodes(
        |id, point, t| {
            if id < previous {
                current = ids.partition_point(|&v| v < id);
            }
            previous = id;
            while current < ids.len() && ids[current] < id {
                current += 1;
            }
            if ids.get(current) != Some(&id) {
                return Ok(());
            }
            let n = &mut nodes[current];
            n.found = true;
            n.point = point;
            if let Some(t) = t {
                n.blocked = blocked(t, mode);
                (n.kind, n.penalty) = junction(t, mode);
                if get(t, "highway") == "motorway_junction" && !get(t, "ref").is_empty() {
                    exit_refs.insert(id, get(t, "ref").to_owned());
                }
            } else {
                n.blocked = false;
                n.kind = [0; 2];
                n.penalty = [0; 2];
            }
            Ok(())
        },
        &ids,
    )?;
    let mut exits = HashMap::default();
    let mut node_ids = Vec::new();
    // Both tables are sorted, so promote junctions with one merge pass.
    let mut i = 0;
    for id in junctions {
        while i < ids.len() && ids[i] < id {
            i += 1;
        }
        if ids.get(i) == Some(&id) {
            if !nodes[i].found {
                continue;
            }
            let index = u32::try_from(g.nodes.len())?;
            nodes[i].index = index;
            if let Some(code) = exit_refs.remove(&id) {
                exits.insert(index, code);
            }
            node_ids.push(id);
            g.nodes.push(nodes[i].point);
        }
    }
    add_portals(&mut g, &ids, &nodes, config)?;
    for d in 0..=1 {
        merge_penalties(&mut nodes, d)
    }
    // Resolve arbitrary way order against the sorted id table. An
    // adaptive high-bit directory bounds the auxiliary index to about 2 MiB
    // and keeps each binary search within a short contiguous slice.
    let first = ids.first().copied().unwrap_or_default();
    let span = ids.last().copied().unwrap_or(first).wrapping_sub(first) as u64;
    let bits = ids.len().max(1).ilog2().saturating_sub(4).min(18);
    let shift = (64 - span.leading_zeros()).saturating_sub(bits).min(63);
    let bucket = |id: i64| (id.wrapping_sub(first) as u64 >> shift) as usize;
    let mut offsets = Vec::<usize>::with_capacity((span >> shift) as usize + 2);
    offsets.push(0);
    for (pos, &id) in ids.iter().enumerate() {
        offsets.resize(bucket(id) + 1, pos);
    }
    offsets.push(ids.len());
    let node = |id: i64| {
        let b = bucket(id);
        let start = offsets[b];
        // refs is the original table from which ids was deduplicated.
        let index = ids[start..offsets[b + 1]]
            .binary_search(&id)
            .expect("indexed way reference");
        nodes[start + index]
    };
    let mut start = 0;
    let mut segment = Vec::<Node>::new();
    for (i, way) in ways.iter().enumerate() {
        let sequence = &refs[start..way.end];
        start = way.end;
        let road = &mut g.roads[i];
        if road.duration > 0 {
            let mut prev = None;
            let mut length = 0.;
            for id in sequence {
                let n = node(*id);
                if !n.found {
                    continue;
                }
                if let Some(p) = prev {
                    length += meters(p, n.point)
                }
                prev = Some(n.point)
            }
            if length > 0. {
                road.speed = [((length / 1000.) / (road.duration as f64 / 3600.)).max(1.); 2]
            }
        }
        segment.clear();
        let is_link = classes(mode)[road.class as usize].0.ends_with("_link");
        let empty = HashMap::default();
        for id in sequence {
            let n = node(*id);
            if !n.found || n.blocked {
                segment.clear();
                continue;
            }
            if !segment.is_empty() {
                segment.push(n)
            }
            if n.index != NONE {
                if segment.len() >= 2 {
                    add_segment(
                        &mut g,
                        i as u32,
                        &segment,
                        if is_link { &exits } else { &empty },
                    )?;
                }
                segment.clear();
                segment.push(n)
            }
        }
    }
    drop((nodes, ids, refs, exits, offsets));
    let mut way_ids: Vec<_> = ways.into_iter().map(|w| w.id).collect();
    crate::centre::connect(&mut g, &mut way_ids)?;
    turns::apply(
        &mut g,
        mode,
        &way_ids,
        &node_ids,
        rules,
        config["turnCosts"] != false,
    )?;
    drop((way_ids, node_ids));
    turns::largest_component(&mut g)?;
    Ok(g)
}

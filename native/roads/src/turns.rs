//! Split via-way chains and compile incoming-edge states at intersections.
use crate::{
    extract::{Edge, Graph, Point, NONE},
    profile::{clean, get, window, Sign, Table, Tables, Tags},
};
use anyhow::{ensure, Result};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Default)]
pub(crate) struct Relation {
    pub from: i64,
    pub via: i64,
    pub to: i64,
    pub chain: Vec<i64>,
    kind: Option<bool>,
    window: u32,
    sign: Option<Box<Sign>>,
    reach: u32,
}
impl Relation {
    pub fn parse(&mut self, t: &Tags, tables: &mut Tables) -> bool {
        match get(t, "type") {
            "restriction" => {
                if get(t, "except")
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|v| matches!(v, "motorcar" | "motor_vehicle" | "vehicle"))
                {
                    return false;
                }
                let mut kind = t
                    .get("restriction:motorcar")
                    .copied()
                    .unwrap_or_else(|| get(t, "restriction"));
                let when = t
                    .get("restriction:motorcar:conditional")
                    .copied()
                    .unwrap_or_else(|| get(t, "restriction:conditional"));
                if let Some((restriction, time)) = when.split_once('@') {
                    if let Some(rule) = window(time) {
                        self.window = tables.turns.id(rule);
                        kind = restriction.trim();
                    }
                }
                if !(kind.starts_with("only_") || kind.starts_with("no_")) {
                    return false;
                }
                self.kind = Some(kind.starts_with("only_"));
                if self.chain.is_empty() {
                    self.via != 0
                } else {
                    self.via = 0;
                    self.chain.len() <= 4
                }
            }
            "connectivity" => {
                for (i, item) in get(t, "connectivity").split('|').take(32).enumerate() {
                    let value = item.split_once(':').map(|p| p.1).unwrap_or(item).trim();
                    if !value.is_empty() && !value.eq_ignore_ascii_case("none") {
                        self.reach |= 1 << i
                    }
                }
                self.via != 0 && self.reach != 0
            }
            "destination_sign" => {
                let r = t
                    .get("destination:ref")
                    .copied()
                    .unwrap_or_else(|| get(t, "destination:symbol"));
                let name = clean(get(t, "destination"));
                let code = clean(r);
                if self.via == 0 || (code.is_empty() && name.is_empty()) {
                    return false;
                }
                self.sign = Some(Box::new([
                    code.clone(),
                    String::new(),
                    code,
                    name,
                    String::new(),
                ]));
                true
            }
            _ => false,
        }
    }
}

fn way(g: &Graph, way_ids: &[i64], edge: &Edge) -> i64 {
    way_ids[g.segments[edge.segment as usize].road as usize]
}
fn via_chains(g: &mut Graph, ids: &[i64], rules: &[Relation]) -> Result<()> {
    let involved: HashSet<_> = rules
        .iter()
        .filter(|r| !r.chain.is_empty())
        .flat_map(|r| [r.from, r.to].into_iter().chain(r.chain.iter().copied()))
        .collect();
    if involved.is_empty() {
        return Ok(());
    }
    let mut by_way: HashMap<i64, Vec<usize>> = HashMap::new();
    let mut involved_nodes = HashSet::new();
    for (i, edge) in g.edges.iter().enumerate() {
        let w = way(g, ids, edge);
        if involved.contains(&w) {
            by_way.entry(w).or_default().push(i);
            involved_nodes.extend([edge.from, edge.to]);
        }
    }
    let mut outgoing: HashMap<u32, Vec<usize>> = HashMap::new();
    for (i, e) in g.edges.iter().enumerate() {
        if involved_nodes.contains(&e.from) {
            outgoing.entry(e.from).or_default().push(i)
        }
    }
    for rule in rules.iter().filter(|r| !r.chain.is_empty()) {
        let indices = |id: &i64| by_way.get(id).into_iter().flatten().copied();
        let via: Vec<_> = rule.chain.iter().flat_map(indices).collect();
        let nodes = |i: usize| [g.edges[i].from, g.edges[i].to];
        let via_nodes: HashSet<_> = via.iter().copied().flat_map(nodes).collect();
        let intersect = |id: i64| {
            let mut s: HashSet<_> = indices(&id)
                .flat_map(nodes)
                .filter(|n| via_nodes.contains(n))
                .collect();
            if s.len() == 1 {
                s.drain().next()
            } else {
                None
            }
        };
        let (Some(entry), Some(exit)) = (intersect(rule.from), intersect(rule.to)) else {
            continue;
        };
        if entry == exit {
            continue;
        }
        let mut parents = HashMap::new();
        let mut queue = VecDeque::from([(entry, 0)]);
        while let Some((at, depth)) = queue.pop_front() {
            if at == exit || depth >= 12 {
                break;
            }
            for &i in &via {
                let e = g.edges[i];
                if e.from == at && e.to != entry && !parents.contains_key(&e.to) {
                    parents.insert(e.to, i);
                    queue.push_back((e.to, depth + 1))
                }
            }
        }
        if !parents.contains_key(&exit) {
            continue;
        }
        let mut path = vec![(exit, None)];
        let mut at = exit;
        while at != entry {
            let i = parents[&at];
            at = g.edges[i].from;
            path.push((at, Some(i)));
        }
        path.reverse();
        // Redirect only the relevant approach to a copy of the via chain.
        let mut copies = HashMap::new();
        for &(node, _) in path[1..].iter().chain(&path[..1]) {
            copies.insert(node, u32::try_from(g.nodes.len())?);
            g.nodes.push(g.nodes[node as usize]);
        }
        for i in indices(&rule.from) {
            if g.edges[i].to == entry {
                g.edges[i].to = copies[&entry]
            }
        }
        for (at, next) in path {
            for &i in outgoing.get(&at).into_iter().flatten() {
                let mut edge = g.edges[i];
                if at == exit {
                    if (way(g, ids, &edge) == rule.to) != rule.kind.unwrap_or(false) {
                        continue;
                    }
                } else if next == Some(i) {
                    edge.to = copies[&edge.to]
                } else if rule.kind == Some(true) {
                    continue;
                }
                edge.from = copies[&at];
                g.edges.push(edge);
            }
        }
    }
    Ok(())
}
fn bearings(g: &Graph, e: &Edge) -> (f32, f32) {
    let s = &g.segments[e.segment as usize];
    let pts = g.points(s);
    let n = pts.len();
    let c = (g.nodes[e.from as usize][0] as f64 * 1e-7)
        .to_radians()
        .cos()
        .max(0.05);
    let bearing = |a: Point, b: Point| {
        ((b[1] as f64 - a[1] as f64) * c)
            .atan2(b[0] as f64 - a[0] as f64)
            .to_degrees() as f32
    };
    if s.reverse {
        (bearing(pts[n - 1], pts[n - 2]), bearing(pts[1], pts[0]))
    } else {
        (bearing(pts[0], pts[1]), bearing(pts[n - 2], pts[n - 1]))
    }
}
fn turn_cost(mode: &str, arrive: f32, depart: f32, twin: bool) -> u32 {
    let delta = (depart as f64 - arrive as f64 + 180.).rem_euclid(360.) - 180.;
    let cost = if mode == "car" {
        [150, 40, 15, 20, 8]
    } else {
        [40, 15, 8, 8, 4]
    };
    if twin || delta.abs() >= 150. {
        cost[0]
    } else if delta.abs() < 30. {
        0
    } else if delta.abs() < 60. {
        cost[if delta < 0. { 3 } else { 4 }]
    } else {
        cost[if delta < 0. { 1 } else { 2 }]
    }
}

fn turn(
    rules: &[&Relation],
    to: i64,
    twin: bool,
    out: Edge,
    signs: &mut Table<Sign>,
) -> Option<Edge> {
    let mut result = out;
    let mut only = false;
    let mut permitted = false;
    let mut window = None;
    let mut sign = None;
    for rule in rules {
        if rule.kind == Some(true) {
            only = true;
            permitted |= to == rule.to;
            if rule.window == 0 || window.is_none() {
                window = Some(rule.window)
            }
        }
        if rule.to == to {
            if rule.reach != 0 {
                result.reach = rule.reach
            }
            if let Some(panel) = &rule.sign {
                sign = Some(panel)
            }
        }
    }
    if only {
        if !permitted {
            result.ban = window.filter(|&v| v != 0)?
        }
    } else {
        for rule in rules {
            if rule.kind == Some(false) && rule.to == to && (rule.to != rule.from || twin) {
                if rule.window == 0 {
                    return None;
                }
                result.ban = rule.window;
                break;
            }
        }
    }
    // Only materialize panels when their signed movement is reachable.
    if let Some(panel) = sign {
        result.sign = signs.id((**panel).clone());
    }
    Some(result)
}

type Groups<'a> = HashMap<(u32, i64), Vec<&'a Relation>>;

// Without turn costs only affected approaches need a new state. Decide
// all redirects before copying departures, so chains and cycles through
// consecutive restricted intersections need no recursion or depth limit.
fn sparse(g: &mut Graph, ids: &[i64], groups: &Groups<'_>) -> Result<()> {
    if groups.is_empty() {
        return Ok(());
    }
    let vias: HashSet<_> = groups.keys().map(|key| key.0).collect();
    let mut departures: HashMap<u32, Vec<usize>> = HashMap::new();
    for (i, edge) in g.edges.iter().enumerate() {
        if vias.contains(&edge.from) {
            departures.entry(edge.from).or_default().push(i);
        }
    }
    let mut redirects = Vec::new();
    for (i, incoming) in g.edges.iter().enumerate() {
        if !vias.contains(&incoming.to) {
            continue;
        }
        let Some(group) = groups.get(&(incoming.to, way(g, ids, incoming))) else {
            continue;
        };
        let Some(outputs) = departures.get(&incoming.to) else {
            continue;
        };
        let mut allowed = Vec::new();
        let mut changed = false;
        for &j in outputs {
            let out = g.edges[j];
            if let Some(edge) = turn(
                group,
                way(g, ids, &out),
                incoming.from == out.to,
                out,
                &mut g.tables.signs,
            ) {
                changed |= edge.ban != out.ban || edge.sign != out.sign || edge.reach != out.reach;
                allowed.push((j, edge));
            } else {
                changed = true;
            }
        }
        if changed {
            redirects.push((i, u32::try_from(g.nodes.len())?, allowed));
            g.nodes.push(g.nodes[incoming.to as usize]);
        }
    }
    for &(i, to, _) in &redirects {
        g.edges[i].to = to
    }
    for (_, from, outputs) in redirects {
        for (j, mut edge) in outputs {
            edge.from = from;
            edge.to = g.edges[j].to;
            g.edges.push(edge)
        }
    }
    Ok(())
}

pub(crate) fn apply(
    g: &mut Graph,
    mode: &str,
    ids: &[i64],
    node_ids: &[i64],
    rules: Vec<Relation>,
    costs: bool,
) -> Result<()> {
    if mode == "foot" {
        return Ok(());
    }
    via_chains(g, ids, &rules)?;
    let mut by_via = Groups::new();
    for rule in rules.iter().filter(|r| r.chain.is_empty()) {
        if let Ok(i) = node_ids.binary_search(&rule.via) {
            by_via.entry((i as u32, rule.from)).or_default().push(rule);
        }
    }
    if !costs {
        return sparse(g, ids, &by_via);
    }
    ensure!(g.edges.len() < u32::MAX as usize, "Too many directed edges");
    let mut ends = vec![0u32; g.nodes.len() + 1];
    for e in &g.edges {
        ends[e.to as usize] += 1
    }
    for i in 1..ends.len() {
        ends[i] += ends[i - 1]
    }
    let mut incoming = vec![0; g.edges.len()];
    for (i, e) in g.edges.iter().enumerate().rev() {
        let end = &mut ends[e.to as usize];
        *end -= 1;
        incoming[*end as usize] = i as u32;
    }
    let angles: Vec<_> = g.edges.iter().map(|e| bearings(g, e)).collect();
    let states: Vec<_> = g.edges.iter().map(|e| g.nodes[e.to as usize]).collect();
    let expected: usize = g
        .edges
        .iter()
        .map(|e| (ends[e.from as usize + 1] - ends[e.from as usize]) as usize)
        .sum();
    ensure!(expected < u32::MAX as usize, "Too many turn transitions");
    let mut edges = Vec::with_capacity(expected);
    let windows = std::mem::take(&mut g.tables.turns).list;
    for (i, out) in g.edges.iter().enumerate() {
        let j = out.from as usize;
        for &in_id in &incoming[ends[j] as usize..ends[j + 1] as usize] {
            let inc = &g.edges[in_id as usize];
            let twin = inc.from == out.to;
            let mut e = *out;
            if !by_via.is_empty() {
                if let Some(group) = by_via.get(&(out.from, way(g, ids, inc))) {
                    let Some(result) = turn(group, way(g, ids, out), twin, e, &mut g.tables.signs)
                    else {
                        continue;
                    };
                    e = result;
                    if e.ban > 0 {
                        e.ban = g.tables.turns.id(windows[e.ban as usize - 1]);
                    }
                }
            }
            e.to = i as u32;
            e.from = in_id;
            e.weight = e
                .weight
                .checked_add(turn_cost(mode, angles[in_id as usize].1, angles[i].0, twin))
                .ok_or_else(|| anyhow::anyhow!("Turn weight overflow"))?;
            edges.push(e)
        }
    }
    g.edges = edges;
    g.nodes = states;
    Ok(())
}

fn csr(n: usize, edges: &[Edge], transpose: bool) -> (Vec<u32>, Vec<u32>) {
    let mut rows = vec![0; n + 1];
    let pair = |e: &Edge| {
        if transpose {
            (e.to as usize, e.from)
        } else {
            (e.from as usize, e.to)
        }
    };
    for e in edges {
        rows[pair(e).0] += 1
    }
    for i in 1..=n {
        rows[i] += rows[i - 1]
    }
    let mut targets = vec![0; edges.len()];
    for e in edges.iter().rev() {
        let (u, v) = pair(e);
        rows[u] -= 1;
        targets[rows[u] as usize] = v;
    }
    (rows, targets)
}

// Iterative Kosaraju. Release the forward adjacency before building its
// transpose, and reuse the DFS cursor for component ids and final renumbering.
pub(crate) fn largest_component(g: &mut Graph) -> Result<()> {
    let n = g.nodes.len();
    ensure!(
        n < NONE as usize && g.edges.len() < NONE as usize,
        "Graph exceeds u32 range"
    );
    let mut cursor = vec![NONE; n];
    let mut order = Vec::with_capacity(n);
    let mut stack = Vec::new();
    {
        let (rows, adj) = csr(n, &g.edges, false);
        for start in 0..n {
            if cursor[start] != NONE {
                continue;
            }
            stack.push(start as u32);
            cursor[start] = rows[start];
            while let Some(&v) = stack.last() {
                let i = v as usize;
                if cursor[i] == rows[i + 1] {
                    stack.pop();
                    order.push(v);
                    continue;
                }
                let w = adj[cursor[i] as usize];
                cursor[i] += 1;
                if cursor[w as usize] == NONE {
                    cursor[w as usize] = rows[w as usize];
                    stack.push(w)
                }
            }
        }
    }
    cursor.fill(NONE);
    let (rows, adj) = csr(n, &g.edges, true);
    let mut best = (0, 0);
    for &v in order.iter().rev() {
        if cursor[v as usize] != NONE {
            continue;
        }
        cursor[v as usize] = v;
        stack.push(v);
        let mut size = 0;
        while let Some(i) = stack.pop() {
            size += 1;
            for &w in &adj[rows[i as usize] as usize..rows[i as usize + 1] as usize] {
                if cursor[w as usize] == NONE {
                    cursor[w as usize] = v;
                    stack.push(w)
                }
            }
        }
        if size > best.0 {
            best = (size, v)
        }
    }
    let mut count = 0;
    for (i, component) in cursor.iter_mut().enumerate() {
        if *component == best.1 {
            g.nodes[count] = g.nodes[i];
            *component = count as u32;
            count += 1;
        } else {
            *component = NONE
        }
    }
    g.nodes.truncate(count);
    g.edges.retain_mut(|e| {
        e.from = cursor[e.from as usize];
        e.to = cursor[e.to as usize];
        e.from != NONE && e.to != NONE
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::Segment;

    fn edge(from: u32, to: u32, segment: u32) -> Edge {
        Edge {
            from,
            to,
            weight: 20,
            segment,
            sign: 0,
            reach: 0,
            ban: 0,
        }
    }

    #[test]
    fn avoid_immediate_reverse_only_and_keep_canonical_turn_costs() {
        let ban = Relation {
            from: 88,
            to: 88,
            kind: Some(false),
            ..Default::default()
        };
        assert!(turn(&[&ban], 88, true, edge(1, 0, 0), &mut Table::default()).is_none());
        assert!(turn(&[&ban], 88, false, edge(1, 2, 0), &mut Table::default()).is_some());
        assert_eq!(turn_cost("car", 0., -90., false), 40);
        assert_eq!(turn_cost("car", 0., 90., false), 15);
        assert_eq!(turn_cost("bike", 0., 90., true), 40);
    }

    #[test]
    fn conditional_turn_carries_time_window_instead_of_removing_edge() {
        let ban = Relation {
            from: 88,
            to: 99,
            kind: Some(true),
            window: 4,
            ..Default::default()
        };
        assert_eq!(
            turn(&[&ban], 99, false, edge(1, 2, 0), &mut Table::default())
                .unwrap()
                .ban,
            0
        );
        assert_eq!(
            turn(&[&ban], 77, false, edge(1, 3, 1), &mut Table::default())
                .unwrap()
                .ban,
            4
        );
    }

    fn fork() -> Graph {
        Graph {
            nodes: vec![[0, 0], [10, 0], [20, 0], [20, 10], [20, -10]],
            edges: vec![edge(0, 1, 0), edge(1, 2, 1), edge(2, 3, 2), edge(2, 4, 3)],
            segments: (0..4)
                .map(|road| Segment {
                    road,
                    geom_start: 0,
                    geom_end: 2,
                    reverse: false,
                    dm: 100,
                    junction: 0,
                })
                .collect(),
            ..Graph::default()
        }
    }

    #[test]
    fn via_way_does_not_close_unrelated_approaches() -> Result<()> {
        let mut g = fork();
        let ban = Relation {
            from: 1,
            to: 3,
            chain: vec![2],
            kind: Some(false),
            ..Default::default()
        };
        via_chains(&mut g, &[1, 2, 3, 4], &[ban])?;
        assert_eq!(g.nodes.len(), 7);
        assert_eq!(g.edges[0].to, 6);
        assert_eq!(g.edges.iter().filter(|e| e.from == 2).count(), 2);
        assert_eq!(
            g.edges
                .iter()
                .filter(|e| e.from == 5)
                .map(|e| e.to)
                .collect::<Vec<_>>(),
            [4]
        );
        Ok(())
    }

    #[test]
    fn no_turn_costs_only_splits_restricted_approaches() -> Result<()> {
        let mut g = fork();
        let ban = Relation {
            from: 2,
            to: 3,
            via: 30,
            kind: Some(false),
            ..Default::default()
        };
        apply(
            &mut g,
            "car",
            &[1, 2, 3, 4],
            &[10, 20, 30, 40, 50],
            vec![ban],
            false,
        )?;
        assert_eq!(g.nodes.len(), 6);
        assert_eq!(g.edges[1].to, 5);
        assert_eq!(g.edges.len(), 5);
        assert_eq!((g.edges[4].from, g.edges[4].to), (5, 4));
        Ok(())
    }

    #[test]
    fn component_filter_keeps_largest_mutually_reachable_set() -> Result<()> {
        let mut g = fork();
        g.edges.push(edge(3, 1, 4));
        largest_component(&mut g)?;
        assert_eq!(g.nodes, [[10, 0], [20, 0], [20, 10]]);
        assert_eq!(
            g.edges.iter().map(|e| (e.from, e.to)).collect::<Vec<_>>(),
            [(0, 1), (1, 2), (2, 0)]
        );
        Ok(())
    }
}

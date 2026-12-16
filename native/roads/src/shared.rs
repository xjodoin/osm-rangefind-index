//! Regional bundle. Preserve independent routing partitions and tie order by default.
use crate::{
    extract::{Graph, Point},
    overlay::{bounds, Layout},
    Source,
};
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::{fs, ops::Range, path::Path};

pub(crate) const MODES: [&str; 3] = ["car", "bike", "foot"];

#[derive(Default)]
struct Order {
    ids: Vec<u32>,
    leaves: Vec<Range<usize>>,
}

fn cut<const N: usize>(
    nodes: [&[Point]; N],
    orders: &mut [Order; N],
    ranges: [Range<usize>; N],
    max: usize,
) -> Result<()> {
    let densest = (0..N).max_by_key(|&i| ranges[i].len()).unwrap();
    if ranges[densest].len() <= max {
        for (i, range) in ranges.into_iter().enumerate() {
            orders[i].ids[range.clone()].sort_unstable_by_key(|&id| (nodes[i][id as usize], id));
            orders[i].leaves.push(range);
        }
        return Ok(());
    }
    let [s, w, n, e] = bounds(
        orders[densest].ids[ranges[densest].clone()]
            .iter()
            .map(|&id| nodes[densest][id as usize]),
    );
    let cos = ((f64::from(s) + f64::from(n)) * 5e-8)
        .to_radians()
        .cos()
        .max(0.05);
    let major = usize::from(f64::from(n) - f64::from(s) < (f64::from(e) - f64::from(w)) * cos);
    for axis in [major, 1 - major] {
        let key = |p: Point| (p[axis], p[1 - axis]);
        let ids = &mut orders[densest].ids[ranges[densest].clone()];
        let (_, median, _) =
            ids.select_nth_unstable_by_key(ids.len() / 2, |&id| key(nodes[densest][id as usize]));
        let pivot = key(nodes[densest][*median as usize]);
        let mut left = ranges.clone();
        let mut right = ranges.clone();
        for i in 0..N {
            let ids = &mut orders[i].ids[ranges[i].clone()];
            let mut mid = 0;
            for j in 0..ids.len() {
                if key(nodes[i][ids[j] as usize]) < pivot {
                    ids.swap(mid, j);
                    mid += 1;
                }
            }
            left[i].end = ranges[i].start + mid;
            right[i].start = left[i].end;
        }
        if left.iter().chain(&right).all(|range| !range.is_empty()) {
            cut(nodes, orders, left, max)?;
            return cut(nodes, orders, right, max);
        }
    }
    // A profile may have no network in one half. Keep that cell whole
    // rather than manufacturing dummy nodes, or expanding it without bound.
    ensure!(
        ranges[densest].len() <= max.saturating_mul(2),
        "No shared split within cell capacity"
    );
    cut(nodes, orders, ranges, max.saturating_mul(2))
}

/// Build in a new staging directory. A partial result has no manifest.
/// This opt-in builder retains the selected graphs during layout construction.
pub fn build_shared(pbf: &Path, output: &Path, config: &Value) -> Result<Value> {
    fs::create_dir_all(output)?;
    ensure!(
        fs::read_dir(output)?.next().is_none(),
        "Shared output must be empty"
    );
    let mut source = Source::new(pbf, output, 3)?;
    let mut profiles = json!({});
    if config["shareCar"] != true && config["sharedCuts"] != true {
        // The same partitioner and edge order as independent builds are
        // essential for deterministic equal-cost witnesses and mesh IDs.
        // Release each graph before extracting the next one.
        for mode in MODES {
            let (graph, bytes) = source.graph(mode, config)?;
            profiles[mode] = crate::encode::compact(output, graph, mode, config, bytes)?;
        }
    } else if config["shareCar"] == true {
        let graphs = [
            source.graph("car", config)?.0,
            source.graph("bike", config)?.0,
            source.graph("foot", config)?.0,
        ];
        drop(source);
        joint(output, config, graphs, MODES, [1, 2, 4], &mut profiles)?;
    } else {
        // Keep driving independent. Loading all walking and cycling shapes
        // for a sparse driving network costs more than it saves over HTTP.
        let (car, bytes) = source.graph("car", config)?;
        profiles["car"] = crate::encode::independent(output, car, "car", config, bytes, None)?;
        let graphs = [
            source.graph("bike", config)?.0,
            source.graph("foot", config)?.0,
        ];
        drop(source);
        // A second tree level for the sparser mode tends to cost more
        // endpoint reads than sharing saves. Keep the smaller layout intact.
        let [bike, foot] = graphs.each_ref().map(|g| g.nodes.len());
        if bike.max(foot) > bike.min(foot).saturating_mul(2) {
            for (mode, graph) in ["bike", "foot"].into_iter().zip(graphs) {
                profiles[mode] =
                    crate::encode::independent(output, graph, mode, config, bytes, None)?;
            }
        } else {
            joint(
                output,
                config,
                graphs,
                ["bike", "foot"],
                [2, 4],
                &mut profiles,
            )?;
        }
    }
    crate::encode::publish(
        output,
        json!({"format":"rfroute-multi-v1","profiles":profiles}),
    )
}

fn joint<const N: usize>(
    output: &Path,
    config: &Value,
    mut graphs: [Graph; N],
    modes: [&str; N],
    bits: [u8; N],
    profiles: &mut Value,
) -> Result<()> {
    let max = config["leafNodes"].as_u64().unwrap_or(1280).max(64) as usize;
    let fanout = config["fanout"].as_u64().unwrap_or(8).clamp(2, 65536) as usize;
    let top = config["topMaxCells"].as_u64().unwrap_or(8).max(2) as usize;
    let nodes = graphs.each_ref().map(|g| g.nodes.as_slice());
    let mut orders = nodes.map(|points| Order {
        ids: (0..points.len() as u32).collect(),
        leaves: vec![],
    });
    cut(nodes, &mut orders, nodes.map(|n| 0..n.len()), max)?;
    let layouts = std::array::from_fn(|i| {
        let order = std::mem::take(&mut orders[i]);
        Layout::ordered(&mut graphs[i], order.ids, order.leaves, fanout, top)
    });
    let (geometry, mappings) = crate::encode::shared_geometry(&graphs, &layouts, bits)?;
    for (((mode, graph), layout), mapping) in
        modes.into_iter().zip(graphs).zip(layouts).zip(mappings)
    {
        let manifest =
            crate::encode::write_layout(output, graph, mode, config, layout, &geometry, &mapping)?;
        profiles[mode] = manifest;
    }
    Ok(())
}

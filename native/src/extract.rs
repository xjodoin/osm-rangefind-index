//! Discover relations, searchable way references and block offsets in one
//! scan. Revisit boundary candidates for complete rings, then node blocks
//! for coordinates and locality. Finally replay document candidates in
//! source order and stream directly to gzip. Offsets never leave this run.
mod blocks;
#[cfg(test)]
mod tests;
use crate::{
    documents::{self, Tags},
    geometry::{self, Locality, Point, Relation},
};
use anyhow::{ensure, Context, Result};
use flate2::{write::GzEncoder, Compression};
use osmpbf::RelMemberType;
use roaring::RoaringTreemap;
use rustc_hash::FxHashMap as HashMap;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs::File,
    io::{BufWriter, Write},
    path::Path,
};
// Match the portable reader’s multiplication order for PBF’s default
// hundred-nanodegree grid. Centroids amplify even one ULP of input drift.
fn coord(n: i64) -> f64 {
    if n % 100 == 0 {
        (n / 100) as f64 * (100. * 1e-9)
    } else {
        n as f64 * 1e-9
    }
}
fn tags<'a>(items: impl Iterator<Item = (&'a str, &'a str)>) -> Tags {
    items.map(|(k, v)| (k.to_string(), v.to_string())).collect()
}
fn potential((k, _): (&str, &str)) -> bool {
    k == "name" || k.starts_with("addr:") || crate::tags::CATEGORY_KEYS.contains(&k)
}
struct AsyncBuf {
    buf: Vec<u8>,
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
}
impl AsyncBuf {
    fn finish(mut self) -> Result<()> {
        if !self.buf.is_empty() {
            let chunk = std::mem::take(&mut self.buf);
            self.tx
                .send(chunk)
                .map_err(|_| anyhow::anyhow!("extract gzip writer failed"))?;
        }
        Ok(())
    }
}
impl Write for AsyncBuf {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= 256 * 1024 {
            let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(256 * 1024));
            self.tx
                .send(chunk)
                .map_err(|_| std::io::Error::other("extract gzip writer failed"))?;
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if !self.buf.is_empty() {
            let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(256 * 1024));
            self.tx
                .send(chunk)
                .map_err(|_| std::io::Error::other("extract gzip writer failed"))?;
        }
        Ok(())
    }
}

fn write(w: &mut impl Write, d: Value) -> Result<()> {
    serde_json::to_writer(&mut *w, &d)?;
    w.write_all(b"\n")?;
    Ok(())
}
#[derive(Default)]
struct Coords {
    records: Vec<(i64, Point)>,
}
impl Coords {
    fn get(&self, id: i64) -> Option<Point> {
        self.records
            .binary_search_by_key(&id, |r| r.0)
            .ok()
            .map(|i| self.records[i].1)
    }
}
macro_rules! nodes {
 ($group:expr, $node:ident, $body:block) => {
 for $node in $group.dense_nodes() $body
 for $node in $group.nodes() $body
 }
}
pub fn extract(pbf: &Path, out: &Path) -> Result<u64> {
    extract_with_limit(pbf, out, blocks::MAX_ENTRIES)
}

fn extract_with_limit(pbf: &Path, out: &Path, limit: usize) -> Result<u64> {
    let original = pbf.metadata()?;
    let mut blocks = blocks::Blocks::open(pbf, limit)?;
    let mut relations = Vec::new();
    let mut local = Locality::default();
    let mut boundary = BTreeSet::new();
    let mut ways = HashMap::default();
    let mut used = RoaringTreemap::new();
    let mut interpolation = RoaringTreemap::new();
    let mut coords = Coords::default();
    let mut addresses = HashMap::default();
    let mut docs = 0;
    let out_file = File::create_new(out)?;
    let (gz_tx, gz_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
    let gz_worker = std::thread::Builder::new()
        .name("rf-extract-gz".into())
        .spawn(move || -> Result<()> {
            let mut enc = GzEncoder::new(
                BufWriter::with_capacity(1024 * 1024, out_file),
                Compression::fast(),
            );
            while let Ok(chunk) = gz_rx.recv() {
                enc.write_all(&chunk)?;
            }
            let mut w = enc.finish().context("finish corpus")?;
            w.flush()?;
            w.get_ref().sync_all()?;
            Ok(())
        })?;
    let mut output = AsyncBuf {
        buf: Vec::with_capacity(256 * 1024),
        tx: gz_tx,
    };
    for pass in 1..=4 {
        let keep = |contents: &blocks::Contents| match pass {
            2 => contents.boundary(&boundary),
            3 => contents.nodes,
            _ => contents.documents,
        };
        blocks.scan(pass == 1, keep, |block, contents| {
            for group in block.groups() {
                match pass {
                    1 => {
                        for rel in group.relations() {
                            if !rel
                                .tags()
                                .any(|pair| pair == ("boundary", "administrative"))
                            {
                                continue;
                            }
                            let t = tags(rel.tags());
                            let Some(name) = t.get("name").filter(|n| !n.is_empty()) else {
                                continue;
                            };
                            let Some(level @ (7 | 8)) =
                                t.get("admin_level").and_then(|s| s.parse::<u8>().ok())
                            else {
                                continue;
                            };
                            let mut r = Relation {
                                name: name.clone(),
                                level,
                                members: vec![],
                                labels: vec![],
                            };
                            for m in rel.members() {
                                match (&m.member_type, m.role()?) {
                                    (RelMemberType::Way, "outer" | "inner" | "") => {
                                        r.members.push(m.member_id);
                                    }
                                    (RelMemberType::Node, "admin_centre" | "label") => {
                                        r.labels.push(m.member_id)
                                    }
                                    _ => {}
                                }
                            }
                            if !r.members.is_empty() {
                                relations.push(r);
                            }
                        }
                        // Searchable ways need at least an anchor regardless
                        // of whether later relations also use their full geometry.
                        contents.nodes |=
                            group.dense_nodes().next().is_some() || group.nodes().next().is_some();
                        for way in group.ways() {
                            contents.way(way.id());
                            if !way.tags().any(potential) {
                                continue;
                            }
                            let t = tags(way.tags());
                            if !documents::searchable(&t) {
                                continue;
                            }
                            contents.documents = true;
                            let refs = way.refs().collect::<Vec<_>>();
                            let range = t.contains_key("addr:interpolation");
                            if range || documents::retain_geometry(&t, &refs) {
                                for &id in &refs {
                                    used.insert(id as u64);
                                    if range {
                                        interpolation.insert(id as u64);
                                    }
                                }
                            } else if let Some(id) = refs.first() {
                                used.insert(*id as u64);
                            }
                        }
                    }
                    2 => {
                        for way in group.ways() {
                            if boundary.contains(&way.id()) {
                                let refs = way.refs().collect::<Vec<_>>();
                                used.extend(refs.iter().map(|&id| id as u64));
                                ways.insert(way.id(), refs);
                            }
                        }
                    }
                    3 => {
                        nodes!(group, n, {
                            let id = n.id();
                            if used.contains(id as u64) {
                                coords
                                    .records
                                    .push((id, (coord(n.nano_lat()), coord(n.nano_lon()))));
                                if interpolation.contains(id as u64) {
                                    addresses.insert(
                                        id,
                                        tags(n.tags().filter(|(k, _)| k.starts_with("addr:"))),
                                    );
                                }
                            }
                            if let Some(r) = n.tags().find_map(|(k, v)| {
                                // Even an alias-only node may yield a document.
                                contents.documents = true;
                                if k == "place" {
                                    geometry::radius(v)
                                } else {
                                    None
                                }
                            }) {
                                if let Some((_, s)) =
                                    n.tags().find(|(k, v)| *k == "name" && !v.is_empty())
                                {
                                    local.add_place(
                                        s.to_string(),
                                        (coord(n.nano_lat()), coord(n.nano_lon())),
                                        r,
                                    );
                                }
                            }
                        });
                    }
                    _ => {
                        nodes!(group, n, {
                            if n.tags().next().is_none() {
                                continue;
                            }
                            if let Some(mut d) = documents::document(
                                "node",
                                n.id(),
                                (coord(n.nano_lat()), coord(n.nano_lon())),
                                &tags(n.tags()),
                            ) {
                                local.enrich(&mut d, Some(n.id()));
                                write(&mut output, d)?;
                                docs += 1;
                            }
                        });
                        for way in group.ways() {
                            if !way.tags().any(potential) {
                                continue;
                            }
                            let t = tags(way.tags());
                            if !documents::searchable(&t) {
                                continue;
                            }
                            let refs = way.refs().collect::<Vec<_>>();
                            let geom = documents::retain_geometry(&t, &refs);
                            let range = t.contains_key("addr:interpolation");
                            let pts: Vec<_> = refs
                                .iter()
                                .take(if geom || range { refs.len() } else { 1 })
                                .map(|id| coords.get(*id))
                                .collect();
                            if let Some(Some(anchor)) = pts.first() {
                                let shape = geom
                                    .then(|| {
                                        geometry::polygon(
                                            &pts.iter().flatten().copied().collect::<Vec<_>>(),
                                        )
                                    })
                                    .flatten();
                                let center = shape.as_ref().map(|s| s.0).unwrap_or(*anchor);
                                if let Some(mut d) =
                                    documents::document("way", way.id(), center, &t)
                                {
                                    if let Some((_, g)) = shape {
                                        d["geometry"] = g;
                                    }
                                    local.enrich(&mut d, None);
                                    write(&mut output, d)?;
                                    docs += 1;
                                }
                            }
                            if range {
                                for mut d in
                                    documents::ranges(way.id(), &refs, &pts, &t, &addresses)
                                {
                                    local.enrich(&mut d, None);
                                    write(&mut output, d)?;
                                    docs += 1;
                                }
                            }
                        }
                    }
                }
            }
            Ok(())
        })?;
        if pass == 1 {
            boundary.extend(relations.iter().flat_map(|r| r.members.iter().copied()));
        }
        if pass == 2 {
            boundary.clear();
        }
        if pass == 3 {
            coords.records.sort_unstable_by_key(|p| p.0);
            local.assemble(std::mem::take(&mut relations), &ways, |id| coords.get(id));
            ways = HashMap::default();
            used = RoaringTreemap::new();
            interpolation = RoaringTreemap::new();
        }
    }
    let now = pbf.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            (original.dev(), original.ino()) == (now.dev(), now.ino()),
            "PBF replaced while reading {}",
            pbf.display()
        );
    }
    ensure!(
        now.modified()? == original.modified()? && now.len() == original.len(),
        "PBF changed while reading {}",
        pbf.display()
    );
    ensure!(docs > 0, "empty OSM extract for {}", pbf.display());
    output.finish()?;
    gz_worker
        .join()
        .map_err(|_| anyhow::anyhow!("extract gzip writer panicked"))??;
    Ok(docs)
}

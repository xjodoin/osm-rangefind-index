//! Spatial KD leaves. Splits happen in-place on three 32-bit columns;
//! no display records are retained during partitioning.
use crate::binary::{object, Encode, Packs, Ptr};
use crate::capsules::{Capsules, FIELDS};
use crate::filters::Filters;
use anyhow::Result;
use serde_json::{json, Value};
use std::path::Path;

#[derive(Clone, Copy)]
struct Point {
    lat: i32,
    lon: i32,
    doc: u32,
}
#[derive(Clone, Copy)]
struct Bounds {
    south: i32,
    west: i32,
    north: i32,
    east: i32,
}
impl Bounds {
    fn of(points: &[Point]) -> Self {
        let Point { lat, lon, .. } = points[0];
        let mut b = Self {
            south: lat,
            west: lon,
            north: lat,
            east: lon,
        };
        for p in points {
            b.south = b.south.min(p.lat);
            b.west = b.west.min(p.lon);
            b.north = b.north.max(p.lat);
            b.east = b.east.max(p.lon);
        }
        b
    }
    fn write(self, out: &mut Vec<u8>, base: Option<Self>) {
        if let Some(parent) = base {
            out.var(self.south.abs_diff(parent.south) as usize);
        } else {
            out.zig(self.south)
        }
        out.var(self.north.abs_diff(self.south) as usize);
        if let Some(parent) = base {
            out.var(self.west.abs_diff(parent.west) as usize);
        } else {
            out.zig(self.west)
        }
        out.var(self.east.abs_diff(self.west) as usize);
    }
}
struct Page {
    bbox: Bounds,
    rows: usize,
    ptr: Ptr,
    summary: Vec<u8>,
}
fn width(span: u32) -> u8 {
    if span <= 255 {
        1
    } else if span <= 65535 {
        2
    } else {
        4
    }
}
fn split(points: &mut [Point], size: usize) {
    if points.len() <= size {
        return;
    }
    let b = Bounds::of(points);
    let k = points.len().div_ceil(size) / 2 * size;
    if b.north.abs_diff(b.south) > b.east.abs_diff(b.west) {
        points.select_nth_unstable_by_key(k, |p| (p.lat, p.lon, p.doc));
    } else {
        points.select_nth_unstable_by_key(k, |p| (p.lon, p.lat, p.doc));
    }
    let (lo, hi) = points.split_at_mut(k);
    split(lo, size);
    split(hi, size);
}
// Reuse the first three existing KD splits. Round each bound outwards
// to a hundredth of a degree to keep the worldwide root small.
fn coverage(points: &[Point], size: usize, depth: usize, boxes: &mut Vec<[f64; 4]>) {
    // A leaf straddling the date line would otherwise span the globe.
    if depth == 3 {
        let all = Bounds::of(points);
        if all.east.abs_diff(all.west) > 1_800_000_000 {
            let mut bands: [Option<Bounds>; 8] = [None; 8];
            for p in points {
                let i = ((p.lon as i64 + 1_800_000_000) / 450_000_000) as usize;
                let b = bands[i].get_or_insert_with(|| Bounds::of(std::slice::from_ref(p)));
                b.south = b.south.min(p.lat);
                b.north = b.north.max(p.lat);
                b.west = b.west.min(p.lon);
                b.east = b.east.max(p.lon);
            }
            boxes.extend(bands.into_iter().flatten().map(rounded));
            return;
        }
    }
    if depth > 0 && points.len() > size {
        let (lo, hi) = points.split_at(points.len().div_ceil(size) / 2 * size);
        coverage(lo, size, depth - 1, boxes);
        coverage(hi, size, depth - 1, boxes);
        return;
    }
    boxes.push(rounded(Bounds::of(points)));
}
fn rounded(b: Bounds) -> [f64; 4] {
    let down = |n: i32| f64::from(n.div_euclid(100_000)) / 100.;
    [down(b.south), down(b.west), -down(-b.north), -down(-b.east)]
}

fn leaf(
    points: &[Point],
    packs: &mut Packs,
    filters: &Filters,
    capsules: &mut Option<Capsules>,
) -> Result<Page> {
    let b = Bounds::of(points);
    let mut data = b"RFGL".to_vec();
    data.var(if capsules.is_some() { 2 } else { 1 });
    data.text("location");
    data.var(points.len());
    b.write(&mut data, None);
    let lat = width(b.north.abs_diff(b.south));
    let lon = width(b.east.abs_diff(b.west));
    let doc = width(points.iter().map(|p| p.doc).max().unwrap());
    data.extend([lat, lon, doc]);
    if capsules.is_some() {
        data.var(FIELDS.len());
        for key in FIELDS {
            data.text(key);
        }
    }
    for p in points {
        data.extend(&p.lat.abs_diff(b.south).to_le_bytes()[..lat as usize]);
    }
    for p in points {
        data.extend(&p.lon.abs_diff(b.west).to_le_bytes()[..lon as usize]);
    }
    for p in points {
        data.extend(&p.doc.to_le_bytes()[..doc as usize]);
    }
    if let Some(encoder) = capsules {
        encoder.encode(points.iter().map(|p| p.doc), &mut data)?;
    }
    let mut summary = vec![];
    filters.summary(points.iter().map(|p| p.doc), &mut summary);
    Ok(Page {
        bbox: b,
        rows: points.len(),
        ptr: packs.append(&data)?,
        summary,
    })
}
fn leaves(data: &mut Vec<u8>, pages: &[Page], base: Bounds) {
    data.var(pages.len());
    for page in pages {
        page.bbox.write(data, Some(base));
        data.var(page.rows);
        page.ptr.encode(data, true);
        data.extend(&page.summary);
    }
}
#[derive(Default)]
pub struct Points(Vec<Point>);
impl Points {
    pub fn add(&mut self, doc: &Value, index: u32) {
        if let (Some(lat), Some(lon)) = (doc["geo_lat"].as_f64(), doc["geo_lon"].as_f64()) {
            if lat.abs() <= 90. && lon.abs() <= 180. {
                let round = |n: f64| (n * 1e7 + 0.5).floor() as i32;
                self.0.push(Point {
                    lat: round(lat),
                    lon: if round(lon) == 1_800_000_000 {
                        -1_800_000_000
                    } else {
                        round(lon)
                    },
                    doc: index,
                });
            }
        }
    }
    pub fn finish(
        mut self,
        dir: &Path,
        size: usize,
        filters: &Filters,
        pointers: Option<&Value>,
    ) -> Result<Value> {
        let points = &mut self.0;
        if points.is_empty() {
            return Ok(Value::Null);
        }
        let root = Bounds::of(points);
        let size = size.clamp(32, 8192);
        split(points, size);
        let mut boxes = Vec::new();
        coverage(points, size, 3, &mut boxes);
        let mut capsules = pointers
            .map(|p| Capsules::new(dir, p, points.iter().map(|p| p.doc)))
            .transpose()?;
        let count = points.len().div_ceil(size);
        let branch_size = 128;
        let deep = count > 512;
        let mut packs = Packs::new(dir.join("geo/point-packs"))?;
        let mut payload = vec![];
        let mut branches = 0;
        if !deep {
            let pages = points
                .chunks(size)
                .map(|chunk| leaf(chunk, &mut packs, filters, &mut capsules))
                .collect::<Result<Vec<_>>>()?;
            leaves(&mut payload, &pages, root);
        } else {
            branches = count.div_ceil(branch_size);
            payload.var(branches);
            for (i, group) in points.chunks(branch_size * size).enumerate() {
                let bbox = Bounds::of(group);
                let pages = group
                    .chunks(size)
                    .map(|chunk| leaf(chunk, &mut packs, filters, &mut capsules))
                    .collect::<Result<Vec<_>>>()?;
                let mut branch = b"RFGB".to_vec();
                branch.var(1);
                branch.text("location");
                branch.seq(&[i, i * branch_size]);
                bbox.write(&mut branch, None);
                branch.push(filters.summaries() as u8);
                leaves(&mut branch, &pages, bbox);
                bbox.write(&mut payload, Some(root));
                payload.seq(&[group.len(), i * branch_size, pages.len()]);
                packs.append(&branch)?.encode(&mut payload, true);
                filters.summary(group.iter().map(|p| p.doc), &mut payload);
            }
        }
        drop(capsules);
        let files = packs.finish()?;
        let mut bytes = b"RFGR".to_vec();
        bytes.var(1);
        bytes.text("location");
        bytes.seq(&[points.len(), size, count]);
        root.write(&mut bytes, None);
        bytes.var(files.len());
        for file in files {
            bytes.text(&file);
        }
        let levels = if deep { 2 } else { 1 };
        bytes.extend([levels, filters.summaries() as u8]);
        bytes.append(&mut payload);
        let (file, digest, n) = object(dir, "geo/location", &bytes)?;
        let indexes = if count > 1 {
            vec![cells(dir, points, filters, size)?]
        } else {
            vec![]
        };
        let mut geo = json!({"storage":"range-pack-v1","compression":"gzip-member","directory_format":"rfgeotreeroot-v1","page_format":"rfgeoleafpage-v1","leaf_size":size,"fields":{"location":{"category_cells":indexes,"name":"location","lat_component":"location.lat","lon_component":"location.lon","total":points.len(),"leaf_size":size,"leaves":count,"levels":levels,"branches":branches,"bbox":{"minLatE7":root.south,"maxLatE7":root.north,"minLonE7":root.west,"maxLonE7":root.east},"directory":{"format":"rfgeotreeroot-v1","compression":"gzip-member","file":file,"content_hash":digest,"immutable":true,"bytes":n,"logical_bytes":bytes.len()}}}});
        geo["fields"]["location"]["coverage"] = json!(boxes);
        if pointers.is_some() {
            geo["page_format"] = json!("rfgeoleafpage-v2");
            geo["fields"]["location"]["capsules"] = json!({"format":"rfgeocapsule-v1","page_format":"rfgeoleafpage-v2","fields":FIELDS,"rows":points.len()});
        }
        Ok(geo)
    }
}

// A point's finest tile identifies every coarser route. The external
// merger sorts each point only once per lane instead of writing one tuple
// for every zoom level.
#[derive(PartialEq, Eq, PartialOrd, Ord, Copy, Clone)]
struct Tile {
    y: u16,
    x: u16,
}
impl Tile {
    fn from_point(p: &Point) -> Self {
        let lat = (f64::from(p.lat) / 1e7).clamp(-85.05112878, 85.05112878);
        let lon = f64::from(p.lon) / 1e7;
        let x = (((lon + 180.) / 360.) * 32768.).floor().clamp(0., 32767.) as u16;
        let y = ((1. - lat.to_radians().tan().asinh() / std::f64::consts::PI) * 16384.)
            .floor()
            .clamp(0., 32767.) as u16;
        Self { y, x }
    }
    fn at(self, z: usize) -> Self {
        Self {
            y: self.y >> (15 - z),
            x: self.x >> (15 - z),
        }
    }
    fn id(self) -> u32 {
        (self.y as u32) << 16 | self.x as u32
    }
    fn from_id(id: u32) -> Self {
        Self {
            y: (id >> 16) as u16,
            x: id as u16,
        }
    }
}
fn cell_block(
    key: &str,
    rows: &mut [(Tile, u16, u32)],
    leaf_size: usize,
    index: &mut crate::binary::Directory,
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let block = rows[0].0.at(9);
    let mut body = vec![];
    let mut routes = 0;
    for z in [9, 12, 15] {
        rows.sort_unstable_by_key(|&(tile, code, pos)| (tile.at(z), code, pos));
        for group in rows.chunk_by(|a, b| a.0.at(z) == b.0.at(z) && a.1 == b.1) {
            let tile = group[0].0.at(z);
            body.seq(&[z, tile.x as usize, tile.y as usize, group[0].1 as usize]);
            let members =
                group.chunk_by(|a, b| a.2 as usize / leaf_size == b.2 as usize / leaf_size);
            body.var(members.clone().count());
            let mut prev = 0;
            for points in members {
                let leaf = points[0].2 as usize / leaf_size;
                body.seq(&[leaf - prev, points.len()]);
                prev = leaf;
                let mut last = 0;
                for &(_, _, pos) in points {
                    let ordinal = pos as usize % leaf_size;
                    body.var(ordinal - last);
                    last = ordinal;
                }
            }
            routes += 1;
        }
    }
    let mut data = b"RFGC".to_vec();
    data.seq(&[1, 9, block.x as usize, block.y as usize, routes]);
    data.append(&mut body);
    index.insert(key, &data)?;
    Ok(())
}
fn cells(dir: &Path, points: &[Point], filters: &Filters, size: usize) -> Result<Value> {
    let mut index = crate::binary::Directory::new(dir.join("geo/category-cells"))?;
    let mut codes = filters.types().to_vec();
    codes.sort_unstable();
    let mut runs = crate::runs::Runs::new(dir.join("_build/cells"))?;
    let mut records = 0usize;
    for (pos, p) in points.iter().enumerate() {
        let fine = Tile::from_point(p);
        let block = fine.at(9);
        let code = filters.kind(p.doc);
        for kind in [0, code]
            .into_iter()
            .take(if codes.binary_search(&code).is_ok() {
                2
            } else {
                1
            })
        {
            let key = format!(
                "{:06}|09|{:07}|{:07}|{:05}",
                kind / 16,
                block.y,
                block.x,
                kind
            );
            runs.push(key, pos as u32, fine.id())?;
            records += 3;
        }
    }
    let mut current = String::new();
    let mut rows = vec![];
    runs.drain(|key, pos, tile| {
        let prefix = &key[..25];
        if current != prefix {
            cell_block(
                &format!("location|type|{current}"),
                &mut rows,
                size,
                &mut index,
            )?;
            rows.clear();
            current = prefix.to_string();
        }
        rows.push((Tile::from_id(tile), key[26..].parse()?, pos));
        Ok(())
    })?;
    cell_block(
        &format!("location|type|{current}"),
        &mut rows,
        size,
        &mut index,
    )?;
    let mut directory = index.finish()?;
    for k in ["root", "pages"] {
        directory[k] = json!(format!("geo/{}", directory[k].as_str().unwrap()));
    }
    Ok(
        json!({"field":"location","facet":"type","levels":[9,12,15],"block_zoom":9,"code_group_size":16,"max_cells_per_query":48,"codes":codes,"all_code":0,"records":records,"format":"rfgeocategorycell-v1","directory":directory,"pack_dir":"geo/category-cells/packs"}),
    )
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    #[test]
    fn bounds_include_every_quantized_coordinate() {
        let mut points = (0..1234)
            .map(|doc| Point {
                doc,
                lat: (doc * 1_001_003) as i32 - 700_000_000,
                lon: if doc % 2 == 0 {
                    -1_799_999_999
                } else {
                    1_799_999_999
                },
            })
            .collect::<Vec<_>>();
        split(&mut points, 32);
        let mut boxes = vec![];
        coverage(&points, 32, 3, &mut boxes);
        assert_eq!(boxes.len(), 2);
        for p in points {
            let (y, x) = (p.lat as f64 / 1e7, p.lon as f64 / 1e7);
            assert!(boxes
                .iter()
                .any(|b| y >= b[0] && y <= b[2] && x >= b[1] && x <= b[3]));
        }
        assert!(boxes.iter().all(|b| b[1] > 179. || b[3] < -179.));
    }
}

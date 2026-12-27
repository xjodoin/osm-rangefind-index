//! Geometry, administrative containment and the settlement fallback.
use crate::documents::identity;
use serde_json::{json, Value};
use std::collections::HashMap;

pub type Point = (f64, f64);
pub fn polyline(points: &[Point], scale: f64) -> String {
    let mut result = String::new();
    let mut prev = [0i64; 2];
    for &(a, b) in points {
        for (j, x) in [a, b].into_iter().enumerate() {
            let n = (x * scale + 0.5).floor() as i64;
            let delta = n - prev[j];
            prev[j] = n;
            let mut bits = ((delta << 1) ^ (delta >> 63)) as u64;
            while bits >= 32 {
                result.push((95 + (bits & 31) as u8) as char);
                bits >>= 5;
            }
            result.push((63 + bits as u8) as char);
        }
    }
    result
}
fn bbox<'a>(points: impl Iterator<Item = &'a Point>) -> [f64; 4] {
    points.fold([90., 180., -90., -180.], |[a, b, c, d], &(y, x)| {
        [a.min(y), b.min(x), c.max(y), d.max(x)]
    })
}
fn simplify(points: &[Point], tol: f64, limit: usize) -> Vec<Point> {
    let closed = points.first() == points.last();
    let p = &points[..points.len() - usize::from(closed)];
    if p.len() <= 4 {
        return points.to_vec();
    }
    let mut keep = vec![false; p.len()];
    keep[0] = true;
    keep[p.len() - 1] = true;
    let mut stack = vec![(0, p.len() - 1)];
    while let Some((a, b)) = stack.pop() {
        let (dy, dx) = (p[b].0 - p[a].0, p[b].1 - p[a].1);
        let sq = dy * dy + dx * dx;
        let mut best = tol * tol;
        let mut mid = None;
        for i in a + 1..b {
            let (y, x) = (p[i].0 - p[a].0, p[i].1 - p[a].1);
            let t = if sq > 0. {
                ((x * dx + y * dy) / sq).clamp(0., 1.)
            } else {
                0.
            };
            let dist = (p[i].1 - (p[a].1 + t * dx)).powi(2) + (p[i].0 - (p[a].0 + t * dy)).powi(2);
            if dist > best {
                best = dist;
                mid = Some(i)
            }
        }
        if let Some(i) = mid {
            keep[i] = true;
            stack.push((a, i));
            stack.push((i, b));
        }
    }
    let mut out: Vec<_> = p
        .iter()
        .copied()
        .zip(keep)
        .filter(|x| x.1)
        .map(|x| x.0)
        .collect();
    if out.len() > limit {
        let step = (out.len() - 1) as f64 / (limit - 1) as f64;
        out = (0..limit)
            .map(|i| out[(i as f64 * step).round() as usize])
            .collect()
    }
    if closed {
        if out.len() < 3 {
            out = p[..4].to_vec()
        }
        out.push(out[0]);
    }
    out
}
fn shape(kind: &str, encoded: Value, [s, w, n, e]: [f64; 4]) -> Value {
    json!({"type":kind,"encoding":"polyline","precision":5,"encoded":encoded,"bbox":[w,s,e,n]})
}
pub fn polygon(points: &[Point]) -> Option<(Point, Value)> {
    if points.len() < 4 || points.iter().any(|&(y, x)| y.abs() > 90. || x.abs() > 180.) {
        return None;
    }
    let ring = simplify(points, 1e-5, 256);
    if ring.len() < 4 {
        return None;
    }
    let mut cross = 0.;
    let mut cy = 0.;
    let mut cx = 0.;
    for p in ring.windows(2) {
        let a = p[0].1 * p[1].0 - p[1].1 * p[0].0;
        cross += a;
        cy += (p[0].0 + p[1].0) * a;
        cx += (p[0].1 + p[1].1) * a;
    }
    let closed = ring.first() == ring.last();
    let center = if closed && cross.abs() > 1e-12 {
        (cy / (3. * cross), cx / (3. * cross))
    } else {
        let p = &ring[..ring.len() - usize::from(closed)];
        (
            p.iter().map(|v| v.0).sum::<f64>() / p.len() as f64,
            p.iter().map(|v| v.1).sum::<f64>() / p.len() as f64,
        )
    };
    Some((
        center,
        shape(
            if closed { "Polygon" } else { "LineString" },
            json!(polyline(&ring, 1e5)),
            bbox(ring.iter()),
        ),
    ))
}
pub struct Relation {
    pub name: String,
    pub level: u8,
    pub members: Vec<i64>,
    pub labels: Vec<i64>,
}
struct Boundary {
    name: String,
    rings: Vec<Vec<Point>>,
    bounds: [f64; 4],
}
impl Boundary {
    fn contains(&self, (y, x): Point) -> bool {
        let [s, w, n, e] = self.bounds;
        if y < s || y > n || x < w || x > e {
            return false;
        }
        let mut inside = false;
        for ring in &self.rings {
            for p in ring.windows(2) {
                let ((a, b), (c, d)) = (p[0], p[1]);
                if (a > y) != (c > y) && x < (b - d) * (y - c) / (a - c) + d {
                    inside = !inside;
                }
            }
        }
        inside
    }
    fn attach(&self, d: &mut Value) {
        let mut rings: Vec<_> = self
            .rings
            .iter()
            .map(|r| {
                let [s, w, n, e] = bbox(r.iter());
                ((n - s) * (e - w), r)
            })
            .collect();
        rings.sort_by(|a, b| b.0.total_cmp(&a.0));
        let min = rings[0].0 * 0.005;
        let keep: Vec<_> = rings
            .into_iter()
            .take(16)
            .take_while(|v| v.0 >= min)
            .map(|v| v.1)
            .collect();
        let [s, w, n, e] = bbox(keep.iter().flat_map(|r| r.iter()));
        let tol = 0.0001f64.max((n - s).max(e - w) / 1024.);
        let reduced: Vec<_> = keep.iter().map(|r| simplify(r, tol, 192)).collect();
        let b = bbox(reduced.iter().flatten());
        let encoded: Vec<_> = reduced.iter().map(|r| polyline(r, 1e5)).collect();
        d["geometry"] = if encoded.len() == 1 {
            shape("Polygon", json!(encoded[0]), b)
        } else {
            shape("MultiPolygon", json!(encoded), b)
        };
        d["bbox"] = json!(b);
    }
}
pub fn radius(kind: &str) -> Option<f64> {
    Some(match kind {
        "city" => 15000.,
        "town" | "municipality" => 8000.,
        "village" => 3500.,
        "hamlet" => 1800.,
        _ => return None,
    })
}
type Grid = HashMap<(i32, i32), Vec<usize>>;
fn cell(n: f64) -> i32 {
    (n * 10.).floor() as i32
}
fn register(grid: &mut Grid, [s, w, n, e]: [f64; 4], id: usize) {
    for y in cell(s)..=cell(n) {
        for x in cell(w)..=cell(e) {
            grid.entry((y, x)).or_default().push(id);
        }
    }
}
#[derive(Default)]
pub struct Locality {
    boundaries: Vec<Boundary>,
    places: Vec<(String, Point, f64)>,
    bgrid: Grid,
    pgrid: Grid,
    labels: HashMap<i64, usize>,
}
const DEG: f64 = 6371000. * std::f64::consts::PI / 180.;
impl Locality {
    pub fn add_place(&mut self, name: String, (y, x): Point, r: f64) {
        let a = r / DEG;
        let b = a / y.to_radians().cos().max(0.2);
        register(
            &mut self.pgrid,
            [y - a, x - b, y + a, x + b],
            self.places.len(),
        );
        self.places.push((name, (y, x), r));
    }
    pub fn assemble(
        &mut self,
        mut relations: Vec<Relation>,
        ways: &rustc_hash::FxHashMap<i64, Vec<i64>>,
        coord: impl Fn(i64) -> Option<Point>,
    ) {
        relations.sort_by_key(|r| std::cmp::Reverse(r.level));
        for rel in relations {
            let mut parts = rel
                .members
                .iter()
                .filter_map(|id| ways.get(id))
                .filter(|p| p.len() >= 2)
                .collect::<Vec<_>>();
            let mut rings = vec![];
            while let Some(first) = parts.pop() {
                let mut line = first.clone();
                while line.first() != line.last() {
                    let Some(i) = parts
                        .iter()
                        .position(|p| p.first() == line.last() || p.last() == line.last())
                    else {
                        break;
                    };
                    let seg = parts.remove(i);
                    if seg.first() == line.last() {
                        line.extend(&seg[1..]);
                    } else {
                        line.extend(seg.iter().rev().skip(1));
                    }
                }
                if line.len() >= 4 && line.first() == line.last() {
                    if let Some(r) = line.into_iter().map(&coord).collect::<Option<Vec<_>>>() {
                        rings.push(r)
                    }
                }
            }
            if rings.is_empty() {
                continue;
            }
            let bounds = bbox(rings.iter().flatten());
            if bounds[3] - bounds[1] > 180. {
                continue;
            }
            let id = self.boundaries.len();
            register(&mut self.bgrid, bounds, id);
            for label in rel.labels {
                self.labels.entry(label).or_insert(id);
            }
            self.boundaries.push(Boundary {
                name: rel.name,
                rings,
                bounds,
            });
        }
    }
    pub fn enrich(&self, d: &mut Value, node: Option<i64>) {
        let (y, x) = (d["lat"].as_f64().unwrap(), d["lon"].as_f64().unwrap());
        let key = (cell(y), cell(x));
        let mut inside = self
            .bgrid
            .get(&key)
            .into_iter()
            .flatten()
            .map(|&i| &self.boundaries[i])
            .filter(|b| b.contains((y, x)));
        if d["category"] == "place" {
            if d.get("geometry").is_none() && radius(d["type"].as_str().unwrap_or("")).is_some() {
                let name = identity(d["name"].as_str().unwrap_or(""));
                if let Some(b) = node
                    .and_then(|id| self.labels.get(&id))
                    .map(|&i| &self.boundaries[i])
                    .or_else(|| inside.find(|b| identity(&b.name) == name))
                {
                    b.attach(d);
                }
            }
            return;
        }
        if d["city"].is_string() {
            return;
        }
        let mut city = inside.next().map(|b| &b.name);
        if city.is_none() {
            let mut best = 1.;
            for &i in self.pgrid.get(&key).into_iter().flatten() {
                let (name, (lat, lon), r) = &self.places[i];
                let score = ((y - lat) * DEG)
                    .hypot((x - lon) * DEG * ((y + lat) * 0.5).to_radians().cos())
                    / r;
                if score <= best {
                    best = score;
                    city = Some(name)
                }
            }
        }
        if let Some(city) = city {
            d["city"] = json!(city);
            let s = d["address_search"].as_str().unwrap_or("");
            if s.is_empty() {
                d["address_search"] = json!(city)
            } else if !s.to_lowercase().contains(&city.to_lowercase()) {
                d["address_search"] = json!(format!("{s}, {city}"));
            }
            if d["category"] == "highway" {
                d["street_authority"] =
                    json!(format!("{}, {city}", d["name"].as_str().unwrap_or("")));
            }
        }
    }
}

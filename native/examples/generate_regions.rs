//! Refresh Geofabrik routing metadata or regenerate the worldwide shard set.
use anyhow::{ensure, Context, Result};
use clap::Parser;
use rayon::prelude::*;
use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::PathBuf,
    time::Duration,
};

const HOST: &str = "https://download.geofabrik.de/";
const LIMIT: u64 = 5 * 1024 * 1024 * 1024 / 2;
const CONTINENTS: [&str; 8] = [
    "africa",
    "antarctica",
    "asia",
    "australia-oceania",
    "central-america",
    "europe",
    "north-america",
    "south-america",
];
const EXCLUDE: [&str; 9] = [
    "dach",
    "alps",
    "britain-and-ireland",
    "sea",
    "us-midwest",
    "us-northeast",
    "us-pacific",
    "us-south",
    "us-west",
];
// Independent Pacific extracts that share erroneous ISO codes upstream.
const EXEMPT: [&str; 6] = [
    "american-oceania",
    "ile-de-clipperton",
    "polynesie-francaise",
    "tokelau",
    "wallis-et-futuna",
    "pitcairn-islands",
];

#[derive(Parser)]
struct Args {
    #[arg(long,default_value=concat!(env!("CARGO_MANIFEST_DIR"),"/../regions.json"))]
    config: PathBuf,
    /// Read a saved Geofabrik index-v1.json instead of fetching the catalog.
    #[arg(long)]
    index: Option<PathBuf>,
    /// Update only coverage and ISO metadata of existing shards.
    #[arg(long)]
    bboxes_only: bool,
    /// Skip final HEAD checks. Splitting oversized parents still needs sizes.
    #[arg(long)]
    no_verify: bool,
    /// Print the proposed JSON without touching the configuration.
    #[arg(long)]
    dry_run: bool,
}

fn bbox(coords: &Value) -> Result<Value> {
    fn collect(v: &Value, lat: &mut [f64; 2], lon: &mut Vec<f64>) {
        if let Some(pair) = v.as_array() {
            if let (Some(x), Some(y)) = (v[0].as_f64(), v[1].as_f64()) {
                if y.abs() <= 90. {
                    lat[0] = lat[0].min(y);
                    lat[1] = lat[1].max(y);
                    lon.push((x + 180.).rem_euclid(360.) - 180.);
                }
            } else {
                for child in pair {
                    collect(child, lat, lon);
                }
            }
        }
    }
    let mut lat = [90., -90.];
    let mut lon = Vec::new();
    collect(coords, &mut lat, &mut lon);
    ensure!(!lon.is_empty(), "missing coverage geometry");
    lon.sort_unstable_by(f64::total_cmp);
    // Remove the largest unoccupied longitude arc. West > east means
    // the result crosses the antimeridian.
    let (mut gap, mut west, mut east) = (-1., 0., 0.);
    for i in 0..lon.len() {
        let next = lon[(i + 1) % lon.len()];
        let step = if i + 1 == lon.len() {
            next + 360. - lon[i]
        } else {
            next - lon[i]
        };
        if step > gap {
            gap = step;
            west = next;
            east = lon[i];
        }
    }
    if gap <= 0.000001 {
        west = -180.;
        east = 180.;
    }
    Ok(json!(
        [lat[0], west, lat[1], east].map(|n| (n * 1e6 + 0.5).floor() / 1e6)
    ))
}

// Older catalogs publish europe/monaco-latest.osm.pbf while current ones
// repeat the basename inside the subdirectory. Preserve stable source keys.
fn source(url: &str) -> Result<&str> {
    let name = url
        .strip_prefix(HOST)
        .and_then(|s| s.strip_suffix("-latest.osm.pbf"))
        .context("unexpected PBF URL")?;
    ensure!(
        name.split('/').all(|s| !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')),
        "invalid PBF path {name}"
    );
    if let Some((prefix, last)) = name.rsplit_once('/') {
        if prefix.rsplit('/').next() == Some(last) {
            return Ok(prefix);
        }
    }
    Ok(name)
}

struct Catalog<'a> {
    by_id: BTreeMap<&'a str, &'a Value>,
    by_path: BTreeMap<&'a str, &'a str>,
}
fn codes<'a>(props: &'a Value, key: &str) -> BTreeSet<&'a str> {
    props[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}
impl<'a> Catalog<'a> {
    fn parse(index: &'a Value) -> Result<Self> {
        let mut by_id = BTreeMap::new();
        let mut by_path = BTreeMap::new();
        for f in index["features"].as_array().context("missing features")? {
            let p = &f["properties"];
            let id = p["id"].as_str().context("missing Geofabrik id")?;
            ensure!(by_id.insert(id, f).is_none(), "duplicate Geofabrik id {id}");
            if let Some(url) = p["urls"]["pbf"].as_str() {
                ensure!(
                    by_path.insert(source(url)?, id).is_none(),
                    "duplicate source {url}"
                );
            }
        }
        Ok(Self { by_id, by_path })
    }
    fn children(&self, id: &str) -> Vec<&'a str> {
        let prefix = format!("{id}/");
        self.by_id
            .iter()
            .filter_map(|(&name, row)| {
                (!EXCLUDE.contains(&name)
                    && (row["properties"]["parent"] == id || name.starts_with(&prefix)))
                .then_some(name)
            })
            .collect()
    }
    fn metadata(&self, id: &str, row: &mut Value, groups: bool) -> Result<()> {
        let f = self.by_id[id];
        let p = &f["properties"];
        let mut countries = codes(p, "iso3166-1:alpha2");
        let subdivisions = codes(p, "iso3166-2");
        let mut chain = vec![];
        for (index, _) in id.match_indices('/') {
            if let Some(parent) = self.by_id.get(&id[..index]) {
                countries.extend(codes(&parent["properties"], "iso3166-1:alpha2"));
            }
        }
        if let Some((first, _)) = id.split_once('/') {
            chain.push(first);
        }
        let mut seen = BTreeSet::new();
        let mut parent = p["parent"].as_str().filter(|p| !p.is_empty());
        while let Some(name) = parent {
            ensure!(seen.insert(name), "cycle in Geofabrik ancestry of {id}");
            let short = name.rsplit('/').next().unwrap();
            if !chain.contains(&short) {
                chain.push(short);
            }
            let Some(next) = self.by_id.get(name) else {
                break;
            };
            let props = &next["properties"];
            countries.extend(codes(props, "iso3166-1:alpha2"));
            parent = props["parent"].as_str().filter(|p| !p.is_empty());
        }
        if groups && !chain.is_empty() {
            row["groups"] = json!(chain);
        }
        for (key, values) in [
            ("countryCodes", countries),
            ("subdivisionCodes", subdivisions),
        ] {
            if values.is_empty() {
                row.as_object_mut().context("invalid region")?.remove(key);
            } else {
                row[key] = json!(values);
            }
        }
        row["bbox"] =
            bbox(&f["geometry"]["coordinates"]).with_context(|| format!("geometry for {id}"))?;
        Ok(())
    }

    fn refresh(&self, config: &mut Value) -> Result<()> {
        for row in config["regions"]
            .as_array_mut()
            .context("missing regions")?
        {
            let path = row["geofabrik"].as_str().context("missing region path")?;
            let id = self
                .by_path
                .get(path)
                .with_context(|| format!("unknown region path {path}"))?;
            self.metadata(id, row, false)?;
        }
        Ok(())
    }

    fn generate(
        &self,
        verify: bool,
        size: impl Fn(&str) -> Result<u64> + Sync,
    ) -> Result<Vec<Value>> {
        let mut selected = vec!["russia"];
        for continent in CONTINENTS {
            let children = self.children(continent);
            if children.is_empty() {
                selected.push(continent);
            } else {
                selected.extend(children.into_iter().filter(|s| !s.contains('/')));
            }
        }
        let mut sizes = BTreeMap::new();
        let pool = rayon::ThreadPoolBuilder::new().num_threads(8).build()?;
        for depth in 0..=3 {
            let mut parents = BTreeMap::new();
            for &id in &selected {
                ensure!(self.by_id.contains_key(id), "missing Geofabrik region {id}");
                if depth < 3 {
                    let children = self.children(id);
                    if !children.is_empty() {
                        parents.insert(id, children);
                    }
                }
            }
            let measured = pool.install(|| {
                selected
                    .par_iter()
                    .filter(|&&id| (verify || parents.contains_key(id)) && !sizes.contains_key(id))
                    .map(|&id| -> Result<_> {
                        let url = self.by_id[id]["properties"]["urls"]["pbf"]
                            .as_str()
                            .context("missing PBF URL")?;
                        Ok((id, size(url).with_context(|| format!("HEAD {url}"))?))
                    })
                    .collect::<Result<Vec<_>>>()
            })?;
            sizes.extend(measured);
            parents.retain(|id, _| sizes[id] > LIMIT);
            if parents.is_empty() {
                break;
            }
            selected = selected
                .into_iter()
                .flat_map(|id| parents.remove(id).unwrap_or_else(|| vec![id]))
                .collect();
        }
        let mut short_counts = BTreeMap::new();
        for &id in &selected {
            *short_counts
                .entry(id.rsplit('/').next().unwrap())
                .or_insert(0) += 1;
        }
        selected.sort_by_key(|id| id.rsplit('/').next().unwrap());
        let mut countries = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut rows = vec![];
        for id in selected {
            let props = &self.by_id[id]["properties"];
            if !EXEMPT.contains(&id) {
                for code in codes(props, "iso3166-1:alpha2") {
                    ensure!(countries.insert(code), "duplicate country {code} at {id}");
                }
            }
            let short = id.rsplit('/').next().unwrap();
            let name = if short_counts[short] > 1 {
                id.replace('/', "-")
            } else {
                short.to_owned()
            };
            ensure!(ids.insert(name.clone()), "duplicate region id {name}");
            let path = source(props["urls"]["pbf"].as_str().context("missing PBF URL")?)?;
            let mut row = json!({"id":name,"geofabrik":path});
            if id == "ile-de-clipperton" {
                row["roadIndexes"] = json!(false);
            }
            self.metadata(id, &mut row, true)?;
            rows.push(row);
        }
        Ok(rows)
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let client = Client::builder()
        .timeout(Duration::from_secs(90))
        .user_agent("osm-rangefind-index/0.1")
        .build()?;
    let index = if let Some(path) = args.index {
        serde_json::from_slice(&fs::read(path)?)?
    } else {
        client
            .get(format!("{HOST}index-v1.json"))
            .send()?
            .error_for_status()?
            .json()?
    };
    let catalog = Catalog::parse(&index)?;
    let mut config: Value = serde_json::from_slice(&fs::read(&args.config)?)?;
    if args.bboxes_only {
        catalog.refresh(&mut config)?;
    } else {
        let rows = catalog.generate(!args.no_verify, |url| {
            let head = client.head(url).send()?.error_for_status()?;
            let size = head
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .context("missing PBF size")?
                .to_str()?
                .parse()?;
            ensure!(size > 0, "empty extract");
            Ok(size)
        })?;
        for previous in config["regions"].as_array().context("missing regions")? {
            if !rows.iter().any(|r| r["id"] == previous["id"]) {
                eprintln!("Geofabrik regeneration removes region {}. Review the proposed set before deployment.",previous["id"]);
            }
        }
        config["regions"] = Value::Array(rows);
    }
    let bytes = serde_json::to_string_pretty(&config)? + "\n";
    if args.dry_run {
        print!("{bytes}");
    } else {
        let dest = args.config.canonicalize()?;
        let mut tmp = tempfile::NamedTempFile::new_in(dest.parent().context("config directory")?)?;
        tmp.write_all(bytes.as_bytes())?;
        tmp.as_file()
            .set_permissions(dest.metadata()?.permissions())?;
        tmp.as_file().sync_all()?;
        tmp.persist(&dest)?;
        eprintln!(
            "Updated {} regions in {}",
            config["regions"].as_array().unwrap().len(),
            dest.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn conventional_wrapped_and_invalid_boxes() -> Result<()> {
        assert_eq!(
            bbox(&json!([[[-79.76483, 40.43922], [-71.6608, 45.01766]]]))?,
            json!([40.43922, -79.76483, 45.01766, -71.6608])
        );
        assert_eq!(
            bbox(&json!([
                [[[127., 37.3], [179., 82.1]]],
                [[[-179., 50.], [-169., 70.]]]
            ]))?,
            json!([37.3, 127., 82.1, -169.])
        );
        assert!(bbox(&Value::Null).is_err());
        assert!(bbox(&json!([10., 100.])).is_err());
        Ok(())
    }
    #[test]
    fn expansion_preserves_logical_parents_and_checks_overlap() -> Result<()> {
        let feature = |id: &str, parent: &str| {
            json!({"properties":{"id":id,"parent":parent,
            "urls":{"pbf":format!("{HOST}{id}-latest.osm.pbf")}},"geometry":{"coordinates":[[0.,0.],[1.,1.]]}})
        };
        let mut features = CONTINENTS.map(|id| feature(id, "")).to_vec();
        features.extend([
            feature("russia", ""),
            feature("us", "north-america"),
            feature("us/georgia", "north-america"),
            feature("georgia", "europe"),
            feature("dach", "europe"),
        ]);
        let mut fixture = json!({"features":features});
        let size = |url: &str| {
            Ok(if url.ends_with("/us-latest.osm.pbf") {
                LIMIT + 1
            } else {
                1
            })
        };
        let rows = Catalog::parse(&fixture)?.generate(true, size)?;
        ensure!(
            rows.iter()
                .any(|r| r["id"] == "us-georgia" && r["groups"] == json!(["us", "north-america"])),
            "lost nested state"
        );
        ensure!(rows.iter().any(|r| r["id"] == "georgia"), "lost country");
        ensure!(
            !rows.iter().any(|r| r["id"] == "us" || r["id"] == "dach"),
            "overlap"
        );
        for i in [0, 1] {
            fixture["features"][i]["properties"]["iso3166-1:alpha2"] = json!(["XX"]);
        }
        assert!(Catalog::parse(&fixture)?.generate(true, size).is_err());
        Ok(())
    }

    #[test]
    fn refresh_preserves_ids_overrides_and_source_paths() -> Result<()> {
        let index = json!({"features":[
            {"properties":{"id":"us","iso3166-1:alpha2":["US"]}},
            {"properties":{"id":"us/georgia","parent":"us","iso3166-2":["US-GA"],"urls":{"pbf":"https://download.geofabrik.de/north-america/us/georgia/georgia-latest.osm.pbf"}},"geometry":{"coordinates":[[[-83,32],[-82,33]]]}}
        ]});
        let mut config = json!({"regions":[{"id":"us-georgia","geofabrik":"north-america/us/georgia","overrides":{"a":1},"countryCodes":["GE"]}]});
        Catalog::parse(&index)?.refresh(&mut config)?;
        let row = &config["regions"][0];
        assert_eq!(row["id"], "us-georgia");
        assert_eq!(row["countryCodes"], json!(["US"]));
        assert_eq!(row["subdivisionCodes"], json!(["US-GA"]));
        assert_eq!(row["overrides"]["a"], 1);
        Ok(())
    }
}

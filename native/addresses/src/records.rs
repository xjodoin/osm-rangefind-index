use crate::{item, list, scalar};
use anyhow::{ensure, Context, Result};
use flate2::read::MultiGzDecoder;
use rangefind::authority::normalize_postal_code_spacing;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Record {
    pub id: String,
    pub house_number: String,
    pub street: String,
    pub unit: String,
    pub city: String,
    pub district: String,
    pub state: String,
    pub postcode: String,
    pub country: String,
    pub lat: f64,
    pub lon: f64,
    pub url: String,
    pub kind: String,
}

pub(crate) fn clean(s: &str) -> String {
    if !s.contains(|c: char| c <= '\u{1f}' || matches!(c, '\u{85}' | '\u{2028}' | '\u{2029}')) {
        return s.trim().to_owned();
    }
    let mut result = String::with_capacity(s.len());
    let mut control = false;
    for c in s.chars() {
        if c <= '\u{1f}' || matches!(c, '\u{85}' | '\u{2028}' | '\u{2029}') {
            if !control {
                result.push(' ')
            }
            control = true;
        } else {
            result.push(c);
            control = false;
        }
    }
    result.trim().to_owned()
}

fn field(v: &Value, d: &Value, names: &[&str]) -> String {
    let raw = names
        .iter()
        .find_map(|&name| v.get(name).filter(|k| !k.is_null()))
        .unwrap_or(&d[names[0]]);
    if let Some(s) = raw.as_str() {
        clean(s)
    } else {
        scalar(raw)
    }
}
fn coordinate(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| item(v).parse().ok())
        .filter(|x| x.is_finite())
}

impl Record {
    fn valid(self) -> Option<Self> {
        if !(-90.0..=90.0).contains(&self.lat) || !(-180.0..=180.0).contains(&self.lon) {
            return None;
        }
        match self.kind.as_str() {
            "postal_code" if !self.postcode.is_empty() => Some(self),
            "address" if !self.house_number.is_empty() && !self.street.is_empty() => Some(self),
            _ => None,
        }
    }

    fn from_value(v: &Value, d: &Value) -> Option<Self> {
        if v["active"] == false || v["deleted"] == true {
            return None;
        }
        let coord = |names: &[&str]| {
            names
                .iter()
                .find_map(|&key| v.get(key).filter(|x| !x.is_null()))
                .and_then(coordinate)
        };
        let lat = coord(&["lat", "latitude"])?;
        let lon = coord(&["lon", "lng", "longitude"])?;
        let get = |keys: &[&str]| field(v, d, keys);
        let kind = if v["kind"] == "postal_code" || v["type"] == "postal_code" {
            "postal_code"
        } else {
            "address"
        };
        let postcode =
            normalize_postal_code_spacing(&get(&["postcode", "postalCode", "postal_code"]))
                .to_uppercase();
        Self {
            id: field(v, &Value::Null, &["id"]),
            house_number: get(&["houseNumber", "house_number"]),
            street: get(&["street"]),
            unit: get(&["unit"]),
            city: get(&["city", "locality"]),
            district: get(&["district", "county"]),
            state: get(&["state", "region"]),
            postcode,
            country: get(&["country", "countryCode", "country_code"]).to_uppercase(),
            lat,
            lon,
            url: get(&["url"]),
            kind: kind.into(),
        }
        .valid()
    }
}

fn parse_index(selection: &Value, header: Option<&[String]>) -> Option<usize> {
    if let Some(names) = header {
        let key = scalar(selection);
        names.iter().rposition(|n| *n == key)
    } else {
        scalar(selection).parse().ok()
    }
}
fn delimited(
    reader: impl Read,
    s: &Value,
    mut visit: impl FnMut(Option<Record>) -> Result<()>,
) -> Result<()> {
    let delimiter = s["delimiter"].as_str().unwrap_or(",");
    ensure!(delimiter.len() == 1, "Expected a one-byte delimiter");
    let mut csv = csv::ReaderBuilder::new()
        .flexible(true)
        .has_headers(false)
        .delimiter(delimiter.as_bytes()[0])
        .from_reader(reader);
    let header = if s["header"].is_array() {
        Some(list(&s["header"]).iter().map(scalar).collect())
    } else if s["header"] == false {
        None
    } else {
        let mut names = csv::StringRecord::new();
        if !csv.read_record(&mut names)? {
            return Ok(());
        }
        Some(names.iter().map(str::to_owned).collect::<Vec<String>>())
    };
    let mut mapping = Vec::new();
    for (name, selection) in s["mapping"].as_object().context("Missing field mapping")? {
        let mut indices = Vec::new();
        if selection.is_array() {
            for part in list(selection) {
                if let Some(i) = parse_index(part, header.as_deref()) {
                    indices.push(i)
                }
            }
        } else if let Some(i) = parse_index(selection, header.as_deref()) {
            indices.push(i)
        }
        mapping.push((name, indices));
    }
    let mut value = if s["defaults"].is_object() {
        s["defaults"].clone()
    } else {
        json!({})
    };
    let mut row = csv::StringRecord::new();
    while csv.read_record(&mut row)? {
        if row.iter().all(str::is_empty) {
            continue;
        }
        for (name, indices) in &mapping {
            let mut field = String::new();
            for &i in indices {
                if let Some(part) = row.get(i).filter(|p| !p.is_empty()) {
                    if !field.is_empty() {
                        field.push(' ')
                    }
                    field.push_str(part);
                }
            }
            value[name.as_str()] = Value::String(field);
        }
        visit(Record::from_value(&value, &s["defaults"]))?;
    }
    Ok(())
}

pub(crate) fn lines<R: Read>(reader: R, mut visit: impl FnMut(&str) -> Result<()>) -> Result<()> {
    let mut buffer = BufReader::with_capacity(256 * 1024, reader);
    let mut row = String::new();
    let mut index = 0u64;
    loop {
        row.clear();
        if buffer.read_line(&mut row)? == 0 {
            break;
        }
        index += 1;
        let line = row.trim_end_matches(['\r', '\n']);
        if !line.trim().is_empty() {
            visit(line).with_context(|| format!("JSONL row {index}"))?
        }
    }
    Ok(())
}

pub(crate) fn read_source(
    s: &Value,
    mut visit: impl FnMut(Option<Record>) -> Result<()>,
) -> Result<()> {
    let path = Path::new(item(&s["path"]));
    let file = File::open(path).with_context(|| format!("Opening {}", path.display()))?;
    let format = item(&s["format"]);
    let mut parse = |reader: &mut dyn Read| -> Result<()> {
        if format == "jsonl" {
            let canonical = s["identity"]["spatialPartition"].is_string();
            lines(reader, |line| {
                if canonical {
                    visit(serde_json::from_str::<Record>(line)?.valid())
                } else {
                    visit(Record::from_value(
                        &serde_json::from_str(line)?,
                        &s["defaults"],
                    ))
                }
            })
        } else {
            delimited(reader, s, &mut visit)
        }
    };
    let default = match path.extension().and_then(|x| x.to_str()) {
        Some("zip") => "zip",
        Some("gz") => "gzip",
        _ => "none",
    };
    match s["compression"].as_str().unwrap_or(default) {
        "gzip" | "gz" => parse(&mut MultiGzDecoder::new(BufReader::with_capacity(
            256 * 1024,
            file,
        ))),
        "none" => parse(&mut BufReader::with_capacity(256 * 1024, file)),
        "zip" => {
            let mut zip = zip::ZipArchive::new(BufReader::with_capacity(256 * 1024, file))?;
            let entry = item(&s["archiveEntry"]);
            if !entry.is_empty() {
                return parse(&mut zip.by_name(entry)?);
            }
            let mut read = false;
            for i in 0..zip.len() {
                let mut file = zip.by_index(i)?;
                if file.is_file() {
                    parse(&mut file)?;
                    read = true;
                }
            }
            ensure!(read, "Empty address ZIP");
            Ok(())
        }
        _ => anyhow::bail!("Unsupported address source compression"),
    }
}

fn source_url(source: &str) -> String {
    // Match encodeURIComponent on each path segment of the provider id.
    let mut url = "https://github.com/openaddresses/openaddresses/blob/master/sources/".to_owned();
    for byte in source.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.!~*'()".contains(&byte) {
            url.push(byte as char)
        } else {
            url.push_str(&format!("%{byte:02X}"))
        }
    }
    url.push_str(".json");
    url
}

pub(crate) fn read_batch(
    s: &Value,
    entry: &Value,
    reader: impl Read,
    mut visit: impl FnMut(Option<Record>) -> Result<()>,
) -> Result<()> {
    let source = item(&entry["source"]);
    let country = source.split('/').next().unwrap_or("").to_uppercase();
    let prefix = [source, item(&entry["layer"]), item(&entry["name"])]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    let url = source_url(source);
    let defaults = &s["defaults"];
    lines(
        MultiGzDecoder::new(BufReader::with_capacity(128 * 1024, reader)),
        |line| {
            let feature: Value = serde_json::from_str(line)?;
            let geom = &feature["geometry"];
            if geom["type"] != "Point" || list(&geom["coordinates"]).len() < 2 {
                return Ok(());
            }
            let coords = &geom["coordinates"];
            let (Some(lon), Some(lat)) = (coordinate(&coords[0]), coordinate(&coords[1])) else {
                return visit(None);
            };
            let p = &feature["properties"];
            let get = |key: &str, default: &str| {
                let value = if p[key].is_null() {
                    &defaults[default]
                } else {
                    &p[key]
                };
                if let Some(s) = value.as_str() {
                    clean(s)
                } else {
                    scalar(value)
                }
            };
            let house_number = get("number", "houseNumber");
            let street = get("street", "street");
            if house_number.is_empty() || street.is_empty() {
                return visit(None);
            }
            let local = if p["hash"].is_null() || p["hash"] == "" {
                &p["id"]
            } else {
                &p["hash"]
            };
            let key = scalar(local);
            let id = if key.is_empty() {
                prefix.clone()
            } else {
                format!("{prefix}/{key}")
            };
            visit(
                Record {
                    id,
                    house_number,
                    street,
                    unit: get("unit", "unit"),
                    city: get("city", "city"),
                    district: get("district", "district"),
                    state: get("region", "state"),
                    postcode: normalize_postal_code_spacing(&get("postcode", "postcode"))
                        .to_uppercase(),
                    country: country.clone(),
                    lat,
                    lon,
                    url: url.clone(),
                    kind: "address".into(),
                }
                .valid(),
            )
        },
    )
}

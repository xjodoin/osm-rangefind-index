//! Preserve the last complete national index if a provider or province is missing.
use crate::{store::Store, *};
use flate2::read::MultiGzDecoder;
use std::io::BufRead;
const URL:&str="https://www.donneesquebec.ca/recherche/dataset/51998b55-7d4c-4381-8c20-0ac1cd9c1b87/resource/2aa06e66-c1d0-4e2f-bf3c-c2e413c3f84d/download/installationscsv.csv";

fn hospitals(reader: impl std::io::Read, rows: &mut Vec<Value>) -> Result<Value> {
    let mut csv = csv::Reader::from_reader(reader);
    let header = csv.headers()?.clone();
    let mut latest = String::new();
    let before = rows.len();
    for rec in csv.records() {
        let rec = rec?;
        let get = |key: &str| {
            header
                .iter()
                .position(|s| s == key)
                .and_then(|n| rec.get(n))
                .with_context(|| format!("missing hospital field {key}"))
        };
        let date = get("DATE_MAJ")?;
        if date > latest.as_str() {
            latest = date.to_owned()
        }
        if get("CHSGS")? != "Oui" && get("CHPSY")? != "Oui" {
            continue;
        }
        if get("LATITUDE")?.is_empty() || get("LONGITUDE")?.is_empty() {
            continue;
        }
        let y = get("LATITUDE")?.parse::<f64>()?;
        let x = get("LONGITUDE")?.parse::<f64>()?;
        if !(y > 44. && y < 63. && x > -80. && x < -57.) {
            continue;
        }
        let code = get("INSTAL_COD")?;
        let name = get("INSTAL_NOM")?;
        ensure!(
            !code.is_empty() && !name.is_empty(),
            "invalid hospital identity"
        );
        rows.push(json!([
            format!("qc/{code}"),
            name,
            "quebec",
            y,
            x,
            "hospital",
            0,
            get("MUN_NOM")?
        ]));
    }
    ensure!(
        rows.len() > before && !latest.is_empty(),
        "No dated Québec hospital records"
    );
    Ok(
        json!({"date":latest,"source":URL,"attribution":"Ministère de la Santé, de la Prévention et des Aînés, Québec, CC BY 4.0","license":"https://creativecommons.org/licenses/by/4.0/","changes":"Selected hospital sites and normalized the fields."}),
    )
}
pub fn refresh(
    paths: &[(String, PathBuf)],
    root: &Value,
    base: &Path,
    store: Option<&Store>,
) -> Result<()> {
    let mut rows = vec![];
    let canada: Vec<_> = root["shards"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| {
            v["groups"]
                .as_array()
                .is_some_and(|g| g.iter().any(|s| s == "canada"))
        })
        .collect();
    if canada.len() != 13 {
        return Ok(());
    }
    for region in canada {
        let path = &paths
            .iter()
            .find(|(k, _)| k == id(region))
            .context("missing Canada region")?
            .1;
        let mut localities = 0;
        let mut input = BufReader::new(MultiGzDecoder::new(BufReader::new(File::open(path)?)));
        let mut line = String::new();
        loop {
            line.clear();
            if input.read_line(&mut line)? == 0 {
                break;
            }
            if !["city", "town", "village", "hospital"]
                .iter()
                .any(|t| line.contains(&format!("\"type\":\"{t}\"")))
            {
                continue;
            }
            let doc: Value = serde_json::from_str(&line)?;
            let hospital = doc["type"] == "hospital";
            if !hospital && doc["category"] != "place" {
                continue;
            }
            let (Some(y), Some(x), Some(name)) = (
                doc["lat"].as_f64(),
                doc["lon"].as_f64(),
                doc["name"].as_str(),
            ) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            ensure!(
                y.abs() <= 90. && x.abs() <= 180. && doc["id"].is_string(),
                "invalid Canadian place"
            );
            if !hospital {
                localities += 1;
            }
            rows.push(json!([
                doc["id"],
                name,
                id(region),
                y,
                x,
                doc["type"],
                doc["population"].as_f64().unwrap_or(0.),
                if hospital {
                    doc["city"].as_str().unwrap_or("")
                } else {
                    ""
                }
            ]));
        }
        ensure!(
            localities > 0,
            "missing Canadian localities for {}",
            id(region)
        );
    }
    rows.sort_by(|a, b| {
        b[6].as_f64()
            .unwrap()
            .total_cmp(&a[6].as_f64().unwrap())
            .then_with(|| a[0].as_str().cmp(&b[0].as_str()))
    });
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()?
        .get(URL)
        .send()?
        .error_for_status()?;
    let h = hospitals(response, &mut rows)?;
    let index = json!({"version":1,"rows":rows,"hospitals":h,"builtAt":root["built_at"],"attribution":"© OpenStreetMap contributors"});
    let key = "canada/places-v1.json";
    if let Some(s) = store {
        let previous = s.previous(key)?;
        if let Some(ref bytes) = previous.bytes {
            let old: Value = serde_json::from_slice(bytes)?;
            ensure!(
                old["builtAt"].as_str() <= index["builtAt"].as_str()
                    && old["hospitals"]["date"].as_str() <= h["date"].as_str(),
                "refusing older Canada index"
            );
        }
        s.commit(key, serde_json::to_vec(&index)?, previous)?;
    }
    save(&base.join(key), &index)
}
#[test]
fn hospital_filter() {
    let mut r = vec![];
    hospitals("DATE_MAJ,CHSGS,CHPSY,LATITUDE,LONGITUDE,INSTAL_COD,INSTAL_NOM,MUN_NOM\n2026-12-01,Oui,Non,45,-73,3,Hôpital,Montréal\n2026-12-01,Non,Non,45,-73,4,Other,Laval\n".as_bytes(),&mut r).unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0][7], "Montréal");
}

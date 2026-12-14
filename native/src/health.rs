//! Portable v1 health resource partitions. Keep normalization and prefix
//! selection in sync with Rangefind's resource_index.js query engine.
use anyhow::{ensure, Context, Result};
use flate2::{write::GzEncoder, Compression};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{BufRead, BufWriter, Write},
    path::Path,
};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

const TYPES: [&str; 7] = [
    "pharmacy",
    "family_doctor",
    "specialist",
    "hospital",
    "clinic",
    "lab",
    "other",
];

fn normalize(text: &str) -> String {
    let mut key = String::new();
    let mut space = false;
    for c in text
        .nfkd()
        .filter(|&c| !is_combining_mark(c))
        .flat_map(char::to_lowercase)
    {
        if c.is_ascii_alphanumeric() {
            if space {
                key.push(' ');
                space = false;
            }
            key.push(c);
        } else {
            space = !key.is_empty();
        }
    }
    key
}

// Stream rows directly into each gzip member. Only compressed data, IDs
// and postings are retained when records of different types are interleaved.
struct Partition {
    data: BufWriter<GzEncoder<Vec<u8>>>,
    ids: HashSet<String>,
    postings: BTreeMap<String, Vec<usize>>,
}

impl Partition {
    fn new(kind: &str) -> Result<Self> {
        let mut data = BufWriter::with_capacity(
            64 * 1024,
            GzEncoder::new(Vec::new(), Compression::default()),
        );
        write!(data, r#"{{"version":1,"type":"{kind}","rows":["#)?;
        Ok(Self {
            data,
            ids: HashSet::new(),
            postings: BTreeMap::new(),
        })
    }

    fn add(&mut self, mut row: Value) -> Result<()> {
        let index = self.ids.len();
        let details = row["details"].take();
        let required = |field: &str| {
            row[field]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .with_context(|| format!("Missing resource {field}"))
        };
        let id = required("id")?;
        let name = required("name")?;
        ensure!(details.is_object(), "Invalid resource details");
        for (field, max) in [("lat", 90.), ("lon", 180.)] {
            ensure!(
                row[field].as_f64().is_some_and(|n| n.abs() <= max),
                "Invalid resource {field}"
            );
        }
        let key = normalize(name);
        let mut text = key.clone();
        if let Some(aliases) = row.get("aliases") {
            for alias in aliases.as_array().context("Expected aliases array")? {
                text.push(' ');
                text.push_str(alias.as_str().context("Invalid resource alias")?);
            }
        }
        if !details["address"].is_null() {
            text.push(' ');
            text.push_str(
                details["address"]
                    .as_str()
                    .context("Invalid resource address")?,
            );
        }
        ensure!(self.ids.insert(id.to_owned()), "Duplicate resource id");
        let words = format!(" {}", normalize(&text));
        for word in words.split_ascii_whitespace().filter(|s| s.len() >= 3) {
            let list = self.postings.entry(word[..3].to_owned()).or_default();
            if list.last() != Some(&index) {
                list.push(index);
            }
        }
        if index != 0 {
            self.data.write_all(b",")?;
        }
        serde_json::to_writer(
            &mut self.data,
            &json!({
                "id":id,"name":name,"lat":row["lat"],"lon":row["lon"],
                "details":details,"key":key,"words":words
            }),
        )?;
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<u8>> {
        self.data.write_all(br#"],"postings":"#)?;
        serde_json::to_writer(&mut self.data, &self.postings)?;
        self.data.write_all(b"}")?;
        Ok(self
            .data
            .into_inner()
            .map_err(|e| e.into_error())?
            .finish()?)
    }
}

pub fn build(inputs: &Path, output: &Path, reader: impl BufRead) -> Result<()> {
    let release = fs::read_to_string(inputs.join("release"))?;
    let checks = crate::read(&inputs.join("inputs.json"))?;
    ensure!(!release.trim().is_empty(), "Missing Overture release");
    ensure!(
        checks.as_object().is_some_and(|items| !items.is_empty()
            && items.iter().all(|(name, hash)| {
                !name.is_empty()
                    && hash
                        .as_str()
                        .is_some_and(|v| v.len() == 64 && v.bytes().all(|c| c.is_ascii_hexdigit()))
            })),
        "Missing or invalid health input checksums"
    );

    let mut groups = BTreeMap::new();
    for kind in TYPES {
        groups.insert(kind, Partition::new(kind)?);
    }
    for (n, line) in reader.lines().enumerate() {
        let row: Value = serde_json::from_str(&line?)
            .with_context(|| format!("Invalid JSON on line {}", n + 1))?;
        let group = row["type"]
            .as_str()
            .and_then(|kind| groups.get_mut(kind))
            .with_context(|| format!("Unknown resource type on line {}", n + 1))?;
        group
            .add(row)
            .with_context(|| format!("Invalid resource on line {}", n + 1))?;
    }
    for (kind, part) in &groups {
        ensure!(!part.ids.is_empty(), "Missing resource type {kind}");
    }
    let mut manifest = json!({
        "version":1,"built":crate::now(),"overture":release.trim(),"inputs":checks,
        "attribution":include_str!("../../scripts/health/NOTICE.md"),
        "license":include_str!("../../scripts/health/CDLA-Permissive-2.0.txt"),
        "partitions":{}
    });
    fs::create_dir(output)?;
    for kind in TYPES {
        let part = groups.remove(kind).unwrap();
        let count = part.ids.len();
        let data = part.finish()?;
        manifest["partitions"][kind] = json!({"sha256":crate::hash(&data),"count":count});
        fs::write(output.join(format!("{kind}.json.gz")), data)?;
    }
    crate::save(&output.join("manifest.json"), &manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;

    fn resource(kind: &str) -> Value {
        json!({"type":kind,"id":"qc:1","name":"Été d’Or","lat":45.5,"lon":-73.5,
               "details":{"sources":["qc:1"],"address":"123 rue Étendard"},
               "aliases":["ＥＴＥ", "Clinique"]})
    }

    #[test]
    fn all_partitions_preserve_notices_and_prefixes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("release"), "2026-01-01.0\n")?;
        crate::save(
            &root.join("inputs.json"),
            &json!({"source":crate::hash("data")}),
        )?;
        let output = root.join("output");
        let rows = TYPES.map(|kind| resource(kind).to_string()).join("\n");
        assert!(build(root, &output, resource("lab").to_string().as_bytes()).is_err());
        assert!(!output.exists());
        build(root, &output, rows.as_bytes())?;
        let m = crate::read(&output.join("manifest.json"))?;
        assert_eq!(m["overture"], "2026-01-01.0");
        assert!(m["attribution"].as_str().unwrap().contains("ODbL"));
        assert!(m["license"].as_str().unwrap().len() > 100);
        for kind in TYPES {
            let bytes = fs::read(output.join(format!("{kind}.json.gz")))?;
            assert_eq!(
                m["partitions"][kind],
                json!({"sha256":crate::hash(&bytes),"count":1})
            );
            let part: Value = serde_json::from_reader(GzDecoder::new(bytes.as_slice()))?;
            assert_eq!(part["type"], kind);
            assert_eq!(
                part["rows"][0]["words"],
                " ete d or ete clinique 123 rue etendard"
            );
            assert_eq!(
                part["postings"],
                json!({"ete":[0],"cli":[0],"123":[0],"rue":[0]})
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_bad_records() -> Result<()> {
        let mut part = Partition::new("lab")?;
        let mut row = resource("lab");
        row["lat"] = json!(91);
        assert!(part.add(row).is_err());
        part.add(resource("lab"))?;
        assert!(part.add(resource("lab")).is_err());
        Ok(())
    }
}

//! Provider acquisition, recoverable regional partitioning and address enrichment.
//! All data paths are local to the work directory, except configured source files.
use anyhow::{bail, ensure, Context, Result};
use chrono::{SecondsFormat, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, BufReader, Write},
    path::Path,
};
use tempfile::NamedTempFile;

mod acquire;
mod enrich;
mod partition;
mod records;
pub use enrich::{enrich, enrich_with_control};

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn read_meta(path: &Path) -> Result<Value> {
    match File::open(path) {
        Ok(file) => serde_json::from_reader(BufReader::new(file))
            .with_context(|| format!("Invalid metadata {}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Value::Null),
        Err(e) => Err(e.into()),
    }
}
fn write_meta(path: &Path, value: &Value) -> Result<()> {
    let parent = path.parent().context("metadata path")?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(&serde_json::to_vec(value)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    sync_dir(parent)
}

fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    Ok(())
}

fn item(v: &Value) -> &str {
    v.as_str().unwrap_or("").trim()
}
fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}
fn scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().into(),
        Value::Number(_) | Value::Bool(_) => canonical(v),
        _ => String::new(),
    }
}

// Checkpoint signatures must match the JavaScript writer. In a projected
// configuration a missing property serializes as "undefined", distinct from null.
fn canonical(v: &Value) -> String {
    match v {
        Value::Object(o) => project(v, o.keys().map(String::as_str).collect()),
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        Value::Number(n) => ryu_js::Buffer::new()
            .format_finite(n.as_f64().unwrap())
            .to_owned(),
        _ => v.to_string(),
    }
}
fn project(v: &Value, mut keys: Vec<&str>) -> String {
    keys.sort_unstable();
    let parts = keys.into_iter().map(|key| {
        format!(
            "{}:{}",
            json!(key),
            v.get(key)
                .map(canonical)
                .unwrap_or_else(|| "undefined".into())
        )
    });
    format!("{{{}}}", parts.collect::<Vec<_>>().join(","))
}
fn hash(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn fingerprint(v: &Value) -> String {
    hash(canonical(v))
}
fn file_sha(path: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    io::copy(&mut File::open(path)?, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}
fn config_hash(s: &Value) -> String {
    hash(project(
        s,
        vec![
            "id",
            "name",
            "provider",
            "apiUrl",
            "tokenEnv",
            "refreshIntervalHours",
            "downloadAttempts",
            "downloadIdleTimeoutMs",
            "partitionConcurrency",
            "partitionCompressionLevel",
            "url",
            "website",
            "format",
            "compression",
            "archiveEntry",
            "delimiter",
            "header",
            "defaults",
            "mapping",
            "includeAddresses",
            "includeUnits",
            "includeCountry",
            "partition",
            "appliesTo",
            "attribution",
            "license",
            "licenseUrl",
        ],
    ))
}

fn safe_id(id: &str) -> Result<&str> {
    ensure!(
        id.starts_with(|c: char| c.is_ascii_alphanumeric())
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
        "Invalid address partition id"
    );
    Ok(id)
}

fn normalize_source(raw: &Value) -> Result<Value> {
    let mut s = raw.clone();
    let id = safe_id(item(&raw["id"]))?.to_ascii_lowercase();
    s["id"] = json!(id);
    for (name, fallback) in [
        ("name", id.as_str()),
        ("format", "delimited"),
        ("provider", "file"),
        ("url", ""),
    ] {
        let value = item(&raw[name]);
        s[name] = json!(if value.is_empty() { fallback } else { value });
    }
    s["provider"] = json!(item(&s["provider"]).to_ascii_lowercase());
    match item(&s["provider"]) {
        "openaddresses-batch" => {
            ensure!(
                s["partition"]["mode"] == "spatial",
                "OpenAddresses requires spatial partitioning"
            );
            for (key, default) in [
                ("apiUrl", "https://batch.openaddresses.io/api"),
                ("tokenEnv", "OPENADDRESSES_TOKEN"),
                ("url", "https://openaddresses.io/"),
            ] {
                if item(&s[key]).is_empty() {
                    s[key] = json!(default)
                }
            }
            s["apiUrl"] = json!(item(&s["apiUrl"]).trim_end_matches('/'));
            s["format"] = json!("openaddresses-geojsonl");
            if s["partitionConcurrency"].is_null() {
                s["partitionConcurrency"] = json!(4)
            }
            ensure!(
                (1..=16).contains(&s["partitionConcurrency"].as_u64().unwrap_or(0)),
                "partitionConcurrency must be 1 to 16"
            );
        }
        "file" => {
            ensure!(
                !item(&s["url"]).is_empty() || !item(&s["path"]).is_empty(),
                "Source {id} needs url or path"
            );
            match item(&s["format"]) {
                "delimited" => ensure!(
                    s["mapping"].is_object(),
                    "Missing address field mapping for {id}"
                ),
                "jsonl" => {}
                _ => bail!("Unsupported address format for {id}"),
            }
            if !s["partition"].is_null() && s["partition"]["mode"] != "spatial" {
                ensure!(
                    !item(&s["partition"]["field"]).is_empty()
                        && s["partition"]["regions"].is_object(),
                    "Missing region partition mapping for {id}"
                );
            }
        }
        _ => bail!("Unsupported address provider for {id}"),
    }
    Ok(s)
}

fn applies(s: &Value, r: &Value) -> bool {
    let rule = &s["appliesTo"];
    let groups = list(&r["groups"]);
    let includes = |k: &str| list(&rule[k]).contains(&r["id"]);
    let overlap = |k: &str| list(&rule[k]).iter().any(|g| groups.contains(g));
    (list(&rule["regions"]).is_empty() || includes("regions"))
        && (list(&rule["groups"]).is_empty() || overlap("groups"))
        && !includes("excludeRegions")
        && !overlap("excludeGroups")
        && s["partition"]["regions"]
            .as_object()
            .is_none_or(|o| o.contains_key(item(&r["id"])))
}

/// Download once per provider and materialize canonical partitions. Pass the
/// complete list of regions even if only a subset will be built. The returned
/// map is keyed by region id and contains no authorization credentials.
pub fn prepare(work: &Path, sources: &Value, regions: &[Value]) -> Result<Value> {
    prepare_with_control(work, sources, regions, &|| false)
}

type Control<'a> = &'a (dyn Fn() -> bool + Sync + 'a);
fn check(stop: Control) -> Result<()> {
    ensure!(!stop(), "Address processing interrupted");
    Ok(())
}

/// As prepare(), with cancellation at record and download boundaries. A
/// completed provider job is appended transactionally before acknowledging
/// cancellation. Returning an error never publishes a partial partition.
pub fn prepare_with_control(
    work: &Path,
    sources: &Value,
    regions: &[Value],
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Value> {
    check(stop)?;
    let mut prepared = json!({"regions":{}});
    for region in regions {
        let id = safe_id(item(&region["id"]))?;
        ensure!(
            prepared["regions"].get(id).is_none(),
            "Duplicate region {id}"
        );
        prepared["regions"][id] = json!({"sources":[],"identity":""});
    }
    if sources.is_null() {
        return Ok(prepared);
    }
    let source_list = sources["sources"]
        .as_array()
        .context("Expected an address sources array")?;
    let mut ids = HashSet::new();
    let mut enabled = Vec::new();
    for raw in source_list.iter().filter(|s| s["enabled"] != false) {
        let s = normalize_source(raw)?;
        ensure!(
            ids.insert(s["id"].clone()),
            "Duplicate address source {}",
            s["id"]
        );
        enabled.push(s);
    }
    for mut s in enabled {
        check(stop)?;
        let matches = regions
            .iter()
            .filter(|r| applies(&s, r))
            .collect::<Vec<_>>();
        if matches.is_empty() {
            continue;
        }
        let id = item(&s["id"]).to_owned();
        let dir = work.join("address-sources").join(&id);
        fs::create_dir_all(&dir)?;
        let http = acquire::client(&s)?;
        let jobs = acquire::fetch(&mut s, &dir, &http, sources["reuseCached"] == true, stop)
            .with_context(|| format!("Acquiring {id}"))?;
        let spatial = s["partition"]["mode"] == "spatial";
        let root = dir.join("partitions");
        let meta = if spatial {
            partition::build(&root, &s, &matches, &jobs, &http, stop)
                .with_context(|| format!("Partitioning {id}"))?
        } else {
            Value::Null
        };
        for region in matches {
            let rid = item(&region["id"]);
            let mut desc = s.clone();
            if spatial {
                let records = meta["regions"][rid].as_u64().unwrap_or(0);
                if records == 0 {
                    continue;
                }
                let compressed = meta["compression"] == "gzip";
                desc["path"] = json!(partition::file(&root, rid, compressed));
                desc["format"] = json!("jsonl");
                desc["compression"] = json!(if compressed { "gzip" } else { "none" });
                desc["identity"]["spatialPartition"] = meta["identity"].clone();
                desc["identity"]["region"] = json!(rid);
                desc["identity"]["records"] = json!(records);
                desc.as_object_mut().unwrap().remove("partition");
                desc.as_object_mut().unwrap().remove("archiveEntry");
            }
            prepared["regions"][rid]["sources"]
                .as_array_mut()
                .unwrap()
                .push(desc);
        }
    }
    for entry in prepared["regions"].as_object_mut().unwrap().values_mut() {
        let ids = list(&entry["sources"])
            .iter()
            .map(|s| json!({"id":s["id"],"identity":s["identity"]}))
            .collect::<Vec<_>>();
        if !ids.is_empty() {
            entry["identity"] = json!(fingerprint(&Value::Array(ids)))
        }
    }
    Ok(prepared)
}

/// Recompute provider and routing fingerprints from sanitized metadata.
/// This dry inspection neither contacts providers nor writes the work tree.
pub fn inspect_cache(input: &Value) -> Result<Value> {
    let regions = input["regions"].as_array().context("Missing region list")?;
    let sources = input["sources"].as_array().context("Missing source list")?;
    let mut report = json!({});
    for raw in sources
        .iter()
        .filter(|s| s["enabled"] != false && s["partition"]["mode"] == "spatial")
    {
        let mut source = normalize_source(raw)?;
        let id = item(&source["id"]).to_owned();
        let provider = &input["providers"][&id];
        let metadata = &provider["meta"];
        let partition = &provider["partition"];
        let config = config_hash(&source);
        let openaddresses = source["provider"] == "openaddresses-batch";
        let mut identity = metadata["identity"].clone();
        ensure!(identity.is_object(), "Missing provider metadata for {id}");
        let download_matches = if openaddresses {
            let entries = metadata["entries"]
                .as_array()
                .context("Missing cached catalog")?;
            ensure!(!entries.is_empty(), "Empty cached catalog");
            identity = acquire::batch_identity(entries, &config);
            true
        } else {
            identity["config"] = json!(config);
            let local = provider
                .get("localBytes")
                .unwrap_or(&metadata["localBytes"]);
            provider["downloadBytes"]
                .as_u64()
                .is_some_and(|v| v > 0 && (local.is_null() || local == v))
        };
        let applicable = regions
            .iter()
            .filter(|r| applies(&source, r) && r["bbox"].is_array())
            .collect::<Vec<_>>();
        source["identity"] = identity.clone();
        let routing = partition::routing_identity(&source, &applicable)?;
        let expected = partition["regions"]
            .as_object()
            .context("Missing region counts")?;
        let required = applicable
            .iter()
            .filter(|r| {
                partition["regions"][item(&r["id"])]
                    .as_u64()
                    .is_some_and(|n| n > 0)
            })
            .collect::<Vec<_>>();
        let present = list(&provider["present"]);
        let missing = required
            .iter()
            .filter(|r| !present.contains(&r["id"]))
            .count();
        let config_matches = metadata["identity"]["config"] == config;
        let source_matches = identity == metadata["identity"] && identity == partition["source"];
        let route_matches = partition["schemaVersion"] == 3
            && partition["identity"] == routing
            && applicable
                .iter()
                .all(|r| expected.get(item(&r["id"])).is_some_and(Value::is_u64));
        let partial = partition["completed"].is_array();
        let reusable =
            config_matches && download_matches && source_matches && route_matches && missing == 0;
        report[&id] = json!({
            "reusable":reusable,"partial":partial,"configMatches":config_matches,
            "sourceMatches":source_matches,"routingMatches":route_matches,
            "localSourceMatches":download_matches,"missingFiles":missing,"requiredFiles":required.len(),
            "rowsRead":partition.get("rowsRead").unwrap_or(&partition["stats"]["rowsRead"]),
            "jobs":identity["jobs"],"completed":partition.get("batches").and_then(Value::as_u64).unwrap_or(list(&partition["completed"]).len() as u64),
            "config":config,"snapshot":identity["snapshot"],"routingIdentity":routing,
        });
    }
    Ok(report)
}

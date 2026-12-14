//! Read and write the same source-only candidate stream as the JS worker.
//! Recheck the OSM duplicate set on every replay, even for unchanged providers.
use super::{
    base_keys, clean, file_sha, fingerprint, item, lines, list, osm_reader, url, write_meta,
    Counts, Output,
};
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::Path;

pub(super) fn key(sources: &[Value], region: &str) -> Result<String> {
    let mut identities = Vec::new();
    let mut provenance = Vec::new();
    for s in sources {
        let ident = &s["identity"];
        let content = if ident["spatialPartition"].is_string() {
            json!(file_sha(Path::new(item(&s["path"])))?)
        } else {
            ident.clone()
        };
        identities
            .push(json!({"id":s["id"],"region":region,"config":ident["config"],"content":content}));
        let mut meta = json!({"id":s["id"],"name":clean(item(&s["name"])),
            "includeAddresses":s["includeAddresses"]!=false,"includeUnits":s["includeUnits"]==true,
            "includeCountry":s["includeCountry"]!=false,"defaults":s["defaults"]});
        if !url(s).is_empty() {
            meta["url"] = json!(clean(url(s)))
        }
        for key in ["license", "attribution"] {
            if !item(&s[key]).is_empty() {
                meta[key] = json!(clean(item(&s[key])))
            }
        }
        provenance.push(meta);
    }
    Ok(fingerprint(
        &json!({"schemaVersion":1,"enrichmentSchemaVersion":1,"identity":identities,
        "sources":provenance,"includePostalCodes":true,"limit":0}),
    ))
}

pub(super) fn usable(path: &Path, meta: &Value, key: &str) -> bool {
    meta["schemaVersion"] == 1
        && meta["key"] == key
        && path
            .metadata()
            .is_ok_and(|m| m.is_file() && meta["bytes"] == m.len())
}

pub(super) fn save(
    path: &Path,
    key: &str,
    bytes: u64,
    totals: &Counts,
    by_source: &[Value],
) -> Result<()> {
    let mut totals = serde_json::to_value(totals)?;
    for key in ["addressesWritten", "osmDuplicates"] {
        totals.as_object_mut().unwrap().remove(key);
    }
    let mut by_source = by_source.to_vec();
    for s in &mut by_source {
        s.as_object_mut().unwrap().remove("addressesWritten");
    }
    write_meta(
        path,
        &json!({"schemaVersion":1,"key":key,"bytes":bytes,"totals":totals,"bySource":by_source}),
    )
}

pub(super) fn replay(
    path: &Path,
    meta: &Value,
    db: &Connection,
    out: &mut Output,
    sources: &[Value],
    filter: &super::BaseFilter,
    stop: crate::Control,
) -> Result<(Counts, Vec<Value>)> {
    let mut counts: Counts = serde_json::from_value(meta["totals"].clone())?;
    let mut by_source = list(&meta["bySource"]).to_vec();
    ensure!(
        by_source.len() == sources.len(),
        "Incompatible cached address source metadata"
    );
    let mut written = vec![0u64; sources.len()];
    let mut lookup = db.prepare("SELECT 1 FROM base WHERE key=?")?;
    let mut postals = 0;
    let mut rows = 0u64;
    lines(osm_reader(path)?, |line| {
        if rows.is_multiple_of(4096) {
            crate::check(stop)?;
        }
        rows += 1;
        let (tag, payload) = line.split_once('\t').context("Missing candidate type")?;
        if tag == "p" {
            postals += 1;
            out.line(payload)?;
            return Ok(());
        }
        let mut duplicate = false;
        let (index, doc) = if let Some(index) = tag.strip_prefix('c') {
            let (keys, doc) = payload.split_once('\t').context("Missing candidate keys")?;
            for key in keys.split('\u{1e}') {
                if filter.possible(key) && lookup.exists([key])? {
                    duplicate = true;
                    break;
                }
            }
            (index, doc)
        } else {
            let index = tag.strip_prefix('j').context("Unknown candidate type")?;
            let (key, loose) = base_keys(&serde_json::from_str(payload)?);
            duplicate = lookup.exists([format!("f\u{1f}{key}")])?
                || lookup.exists([format!("l\u{1f}{loose}")])?;
            (index, payload)
        };
        let num = index.parse::<usize>()?;
        ensure!(num < sources.len(), "Invalid cached source number");
        if duplicate {
            counts.osm_duplicates += 1
        } else {
            out.line(doc)?;
            counts.addresses_written += 1;
            written[num] += 1;
        }
        Ok(())
    })?;
    ensure!(
        postals == counts.postal_docs,
        "Cached postal document count mismatch"
    );
    for (source, num) in by_source.iter_mut().zip(written) {
        source["addressesWritten"] = json!(num)
    }
    Ok((counts, by_source))
}

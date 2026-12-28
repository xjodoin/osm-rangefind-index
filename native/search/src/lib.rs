pub mod access;
mod analysis;
pub mod binary;
mod capsules;
pub mod coverage;
mod docs;
mod generations;
mod geo;
mod geodelta;
mod page_compression;
pub use generations::{regroup, try_update, update};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
mod runs;
mod scoring;
pub mod sidecar;
use anyhow::{ensure, Context, Result};
pub use scoring::stats;
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read},
    path::Path,
};

/// Immutable pack-table keys and their shard-relative directories.
/// The docValueSidecars group uses full shard-relative paths. Other
/// groups store only basenames within the corresponding directory.
pub const PACK_GROUPS: &[(&str, &str)] = &[
    ("docs", "docs/packs"),
    ("terms", "terms/packs"),
    ("postingBlocks", "terms/block-packs"),
    ("docValues", "doc-values/packs"),
    ("docValueSorted", "doc-values/sorted-packs"),
    ("filterBitmaps", "filter-bitmaps/packs"),
    ("authority", "authority/packs"),
    ("facets", "facets/packs"),
    ("geo", "geo/point-packs"),
    ("geoCategoryCells", "geo/category-cells/packs"),
    ("docPages", "docs/page-packs"),
    ("docExtras", "docs/extra-packs"),
    ("queryBundles", "bundles/packs"),
    ("docValueSidecars", "doc-values"),
];

fn scan(path: &Path, mut visitor: impl FnMut(u32, Value) -> Result<()>) -> Result<()> {
    scan_bytes(path, |index, line| {
        let value: Value = serde_json::from_slice(line)
            .with_context(|| format!("invalid record {} in {}", index + 1, path.display()))?;
        visitor(index, value)
    })
}

fn open_stream(path: &Path) -> Result<BufReader<Box<dyn Read>>> {
    let mut reader = BufReader::with_capacity(256 * 1024, File::open(path)?);
    let input: Box<dyn Read> = if reader.fill_buf()?.starts_with(&[0x1f, 0x8b]) {
        Box::new(flate2::bufread::MultiGzDecoder::new(reader))
    } else {
        Box::new(reader)
    };
    Ok(BufReader::with_capacity(256 * 1024, input))
}

fn scan_bytes(path: &Path, mut visitor: impl FnMut(u32, &[u8]) -> Result<()>) -> Result<()> {
    let mut stream = open_stream(path)?;
    let mut line = vec![];
    let mut index = 0;
    loop {
        line.clear();
        if stream.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        visitor(index, line.trim_ascii_end())?;
        index += 1;
        ensure!(index < i32::MAX as u32, "too many documents in one shard");
    }
    Ok(())
}
mod filters;
mod postings;
mod sorted;
fn metadata(config: &Value) -> Value {
    let mut meta = json!({"source":"OpenStreetMap","attribution":"© OpenStreetMap contributors","license":"ODbL-1.0","license_url":"https://www.openstreetmap.org/copyright"});
    if config["additionalSources"]
        .as_array()
        .is_some_and(|v| !v.is_empty())
    {
        meta["additional_sources"] = config["additionalSources"].clone();
    }
    if let Some(map) = config["meta"].as_object() {
        for (k, v) in map {
            meta[k] = v.clone();
        }
    }
    meta
}
/// Build into a new directory. Callers swap the completed directory into
/// place and publish the manifests after their immutable dependencies.
pub fn build(input: &Path, output: &Path, config: &Value) -> Result<Value> {
    fs::create_dir_all(output)?;
    ensure!(
        fs::read_dir(output)?.next().is_none(),
        "expected an empty shard staging directory"
    );
    fs::create_dir(output.join("_build"))?;
    let stage = tempfile::Builder::new()
        .prefix("spool-")
        .tempdir_in(output.join("_build"))?;
    let mut postings = runs::Runs::new(stage.path().join("terms"))?;
    let mut authority = runs::Runs::new(stage.path().join("authority"))?;
    let mut docs = docs::Docs::new(output, config)?;
    let keep_aliases = docs::adaptive(config);
    let content_defined = config["contentDefinedPacks"] == true;
    let mut columns = docs::Columns::new(output, stage.path(), content_defined)?;
    let mut filters = filters::Filters::new();
    let mut points = geo::Points::default();
    let scoring = scoring::Scoring::new(input, config)?;
    let mut measure = scoring::Measure::default();
    let mut initial = vec![];
    let mut corpus = Sha256::new();
    {
        let mut stream = open_stream(input)?;
        let mut batch: Vec<(u32, Vec<u8>)> = Vec::with_capacity(2048);
        let mut line = Vec::new();
        let mut index = 0u32;
        let flush_batch = |batch: &mut Vec<(u32, Vec<u8>)>,
                           measure: &mut scoring::Measure,
                           docs: &mut docs::Docs,
                           initial: &mut Vec<Value>,
                           columns: &mut docs::Columns,
                           filters: &mut filters::Filters,
                           points: &mut geo::Points,
                           postings: &mut runs::Runs,
                           authority: &mut runs::Runs|
         -> Result<()> {
            if batch.is_empty() {
                return Ok(());
            }
            let processed: Vec<Result<_>> = batch
                .par_iter()
                .map(|(idx, raw)| -> Result<_> {
                    let doc: Value = serde_json::from_slice(raw).with_context(|| {
                        format!("invalid place {} in {}", idx + 1, input.display())
                    })?;
                    let terms = analysis::Terms::new(&doc);
                    let lengths = terms.lengths;
                    let scores = terms.scores(scoring.avg);
                    let mut display = docs::payload(&doc, *idx)?;
                    if keep_aliases {
                        if let Some(aliases) = doc.get("aliases").filter(|v| !v.is_null()) {
                            display["aliases"] = aliases.clone();
                        }
                    }
                    let auth = analysis::authority(&doc);
                    Ok((*idx, doc, lengths, display, scores, auth))
                })
                .collect();
            for item in processed {
                let (idx, doc, lengths, display, scores, auth) = item?;
                measure.add_lengths(&doc, lengths);
                docs.add(&display, idx)?;
                if initial.len() < 10 {
                    initial.push(display);
                }
                columns.add(&doc, idx, filters)?;
                points.add(&doc, idx);
                for (key, score) in scores {
                    postings.push(key, idx, score)?;
                }
                for (key, score) in auth {
                    authority.push(key, idx, score)?;
                }
            }
            batch.clear();
            Ok(())
        };
        loop {
            line.clear();
            if stream.read_until(b'\n', &mut line)? == 0 {
                break;
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let trimmed = line.trim_ascii_end();
            corpus.update(trimmed);
            corpus.update(b"\n");
            batch.push((index, trimmed.to_vec()));
            index += 1;
            ensure!(index < i32::MAX as u32, "too many documents in one shard");
            if batch.len() == 2048 {
                flush_batch(
                    &mut batch,
                    &mut measure,
                    &mut docs,
                    &mut initial,
                    &mut columns,
                    &mut filters,
                    &mut points,
                    &mut postings,
                    &mut authority,
                )?;
            }
        }
        flush_batch(
            &mut batch,
            &mut measure,
            &mut docs,
            &mut initial,
            &mut columns,
            &mut filters,
            &mut points,
            &mut postings,
            &mut authority,
        )?;
    }
    ensure!(measure.total > 0, "empty corpus");
    fs::write(
        output.join("_build/corpus.sha256"),
        hex::encode(corpus.finalize()),
    )?;
    let mut manifest = json!({
        "version":1,"engine":"rangefind","meta":metadata(config),
        "features":{"objectPointers":true,"checksummedObjects":true,"contentAddressedObjects":true,"denseDocPointers":true,"rangeDirectoryV2":true,"facetSummaryUint32":true,"docValues":true,"facetDictionaries":true,"authority":true,"mainIndexTypo":true,"geo":true,"suggest":true},
        "object_store":{"format":"rfobject-v1","pointer_format":"rfbp-v1","checksum":"sha256","compression":"gzip-member","immutable_names":true,"name_hash":{"algorithm":"sha256","length":24}},
        "built_at":chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis,true),
        "total":measure.total,"field_stats":{"total":measure.total,"field_totals":measure.totals()},
        "id_map":"docs/id-map.jsonl.gz","docs":docs.finish(output,measure.total as u32)?,
        "initial_results":initial,
        "fields":[
          {"name":"title","path":"search_name","weight":6,"b":0.4,"phrase":true,"proximity":false,"proximityWeight":0},
          {"name":"aliases","path":"aliases","weight":4,"b":0.5,"phrase":true,"proximity":false,"proximityWeight":0},
          {"name":"address","path":"address_search","weight":10,"b":0.2,"phrase":false,"proximity":false,"proximityWeight":0},
          {"name":"body","path":"body","weight":1,"b":0.75,"phrase":false,"proximity":false,"proximityWeight":0}],
        "numbers":[{"name":"population","type":"int","sortable":true},{"name":"prominence","type":"double","sortable":true},{"name":"location.lat","type":"double","sortable":false,"geo_component":"location"},{"name":"location.lon","type":"double","sortable":false,"geo_component":"location"}],
        "booleans":[],"sorts":[],"block_filters":[],
        "rankPrior":{"field":"prominence","boost":0.45,"overfetch":4},
        "analysis":rangefind::analysis::default_analysis_profile(),
        "search":{"postingOrder":"doc-id","typo":{"mode":"main-index","trigger":"zero-or-weak","maxEdits":2,"maxTokenCandidates":8,"maxQueryPlans":5,"maxCorrectedSearches":3,"maxShardLookups":12}}});
    if config["privateIdMap"] == true {
        manifest.as_object_mut().unwrap().remove("id_map");
        manifest["local_id_map"] = json!(true);
    }
    if docs::adaptive(config) {
        manifest["id_map_format"] = json!(docs::ORDINAL_MAP);
    }
    if docs::grouped(config) {
        manifest["features"]["docPages"] = json!(true);
        manifest["features"]["denseDocPointers"] = json!(false);
    }
    let pinned_types = columns.type_codes_for(filters::canonical_type_names());
    columns.finish(output, &mut manifest, config["docValueManifestV2"] == true)?;
    filters.publish(
        output,
        &mut manifest,
        config["adaptiveBitmapsV2"] == true,
        config["roaringBitmapsV3"] == true,
        &pinned_types,
    )?;
    let size = config["overrides"]["geoLeafSize"].as_u64().unwrap_or(512) as usize;
    let capsules = config["overrides"]["geoCapsules"]
        .as_bool()
        .unwrap_or(false);
    manifest["geo"] = points.finish(
        output,
        size,
        &filters,
        capsules.then_some(&manifest["docs"]["pointers"]),
    )?;
    manifest["features"]["geo"] = json!(!manifest["geo"].is_null());
    manifest["features"]["geoCapsules"] = json!(capsules && !manifest["geo"].is_null());
    manifest["features"]["geoCategoryCells"] = json!(manifest["geo"]["fields"]["location"]
        ["category_cells"]
        .as_array()
        .is_some_and(|a| !a.is_empty()));
    if config["adaptivePostings"] == true {
        manifest["features"]["adaptivePostings"] = json!(true);
    }
    postings::terms(
        output,
        postings,
        scoring,
        &filters,
        &mut manifest,
        content_defined,
    )?;
    postings::authority(
        output,
        authority,
        &mut manifest,
        config["compactSuggestions"] == true || config["mixedDocPages"] == true,
        content_defined,
    )?;
    stage.close()?;
    if let Some(version) = required_reader_version(&manifest) {
        manifest["min_rangefind_version"] = json!(version);
    }
    let mut full = manifest.clone();
    // The object collector cannot inspect transitive references inside
    // compressed directories. Keep an exhaustive immutable inventory in
    // the full manifest, including pointer and checksum sidecars.
    for &(group, rel) in PACK_GROUPS {
        let path = output.join(rel);
        let mut entries = vec![];
        if path.try_exists()? {
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("invalid pack name"))?;
                if entry.file_type()?.is_file()
                    && (name.ends_with(".bin") || name.ends_with(".bin.gz"))
                {
                    entries.push(name);
                }
            }
        }
        entries.sort_unstable();
        if group == "docValueSidecars" {
            for name in &mut entries {
                *name = format!("{rel}/{name}");
            }
        }
        // Content keys do not sort by ordinal. Preserve source order for
        // reader-visible tables, including any repeated object references.
        if content_defined {
            let table = match group {
                "postingBlocks" => &manifest["object_store"]["pack_table"][group],
                "docs" => &manifest["docs"]["pointers"]["pack_table"],
                "docPages" => &manifest["docs"]["pages"]["pointers"]["pack_table"],
                "docExtras" => &manifest["docs"]["extras"]["pointers"]["pack_table"],
                "terms" => &manifest["directory"]["pack_table"],
                "authority" => &manifest["authority"]["directory"]["pack_table"],
                _ => &Value::Null,
            };
            if let Some(ordered) = table.as_array() {
                let mut inventory = ordered.iter().filter_map(Value::as_str).collect::<Vec<_>>();
                inventory.sort_unstable();
                inventory.dedup();
                ensure!(entries == inventory, "inconsistent {group} pack table");
                full["object_store"]["pack_table"][group] = table.clone();
                continue;
            }
        }
        full["object_store"]["pack_table"][group] = json!(entries);
    }
    fs::write(output.join("manifest.json"), serde_json::to_vec(&full)?)?;
    fs::write(
        output.join("manifest.min.json"),
        serde_json::to_vec(&manifest)?,
    )?;
    Ok(manifest)
}

/// Use the Rangefind 1.3 storage policy for newly encoded data only.
/// Existing regional checkpoints and shared bases remain valid.
pub fn enable_compact_search(config: &mut Value) {
    for flag in [
        "adaptivePostings",
        "adaptiveBitmapsV2",
        "streetPagesV3",
        "zstdPagesV2",
        "contentDefinedPacks",
    ] {
        if config[flag].is_null() {
            config[flag] = json!(true);
        }
    }
}

/// Use the Rangefind 2.0 storage policy for newly encoded data only:
/// adds `RFBM` v3 Roaring bitmaps and `rfdvm-v2` inline `xxh3-64` doc-value
/// manifests on top of the compact 1.3 layout.
pub fn enable_rangefind_v2_search(config: &mut Value) {
    enable_compact_search(config);
    for flag in ["roaringBitmapsV3", "docValueManifestV2"] {
        if config[flag].is_null() {
            config[flag] = json!(true);
        }
    }
}

/// The minimum is a property of the serialized layout, not the writer build.
/// Recognize unmarked compact bases written before this field was introduced.
pub const COMPACT_READER: &str = "1.3.0";
pub const RANGEFIND_V2_READER: &str = "2.0.1";

pub fn requires_v2_reader(manifest: &Value) -> bool {
    manifest["min_rangefind_version"] == RANGEFIND_V2_READER
        || manifest["features"]["roaringBitmapsV3"] == true
        || manifest["features"]["docValueManifestV2"] == true
}

pub fn requires_compact_reader(manifest: &Value) -> bool {
    let pages = &manifest["docs"]["pages"];
    manifest["min_rangefind_version"] == COMPACT_READER
        || manifest["features"]["adaptiveBitmapsV2"] == true
        || matches!(
            pages["encoding"].as_str(),
            Some("rfdocpagecols-v2" | "rfdocpagecols-v3")
        )
        || pages["compression"] == "gzip-or-zstd-v2"
        || pages["pointers"]["order"] == "hilbert-96-v2"
}

pub fn required_reader_version(manifest: &Value) -> Option<&'static str> {
    if requires_v2_reader(manifest) {
        Some(RANGEFIND_V2_READER)
    } else if requires_compact_reader(manifest) {
        Some(COMPACT_READER)
    } else {
        None
    }
}

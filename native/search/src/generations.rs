//! Copy-on-write incremental builds compatible with Rangefind's generational
//! reader. A replaced document is tombstoned only in its live generation.
//! Corpus fingerprints bind every update to the exact complete input it
//! replaces. Previous manifests and packs are never changed in place.
use crate::sidecar::{Rows, Writer};
use crate::{build, metadata, scan, scan_bytes};
use anyhow::{ensure, Context, Result};
use flate2::{write::GzEncoder, Compression};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader, BufWriter, Read, Write},
    path::Path,
};

const MAX_CHANGES: usize = 1_000_000;
#[derive(Deserialize)]
struct Identity<'a> {
    #[serde(borrow)]
    id: Cow<'a, str>,
}
struct Delta {
    // Keying by fresh row keeps only changed ids and lets us rescan the
    // compressed input once, without retaining payloads or byte offsets.
    rows: HashSet<u32>,
    replaced: HashSet<String>,
    added: HashSet<String>,
    deleted: usize,
    digest: String,
    total: usize,
}

// Partition on the id so both versions always land together. Compare actual
// ids within partitions, not their hashes. No global in-memory corpus map.
fn changes(
    previous: &Path,
    old: &Path,
    fresh: &Path,
    expected: usize,
    scratch: &Path,
) -> Result<Option<Delta>> {
    let shards = expected.div_ceil(200_000).clamp(1, 96);
    let mut writers = (0..2 * shards)
        .map(|i| File::create(scratch.join(i.to_string())).map(BufWriter::new))
        .collect::<std::io::Result<Vec<_>>>()?;
    let mut changes = Delta {
        rows: HashSet::new(),
        replaced: HashSet::new(),
        added: HashSet::new(),
        deleted: 0,
        digest: String::new(),
        total: 0,
    };
    let [(count, digest), (new_count, new_digest)] =
        crate::geodelta::compare(old, fresh, |side, row, line| {
            let identity: Identity = serde_json::from_slice(line)?;
            ensure!(!identity.id.is_empty(), "missing place id");
            let id = identity.id.as_bytes();
            let part = id.iter().fold(0usize, |h, &byte| {
                h.wrapping_mul(131).wrapping_add(byte as usize)
            }) % shards;
            let writer = &mut writers[side * shards + part];
            writer.write_all(&[side as u8])?;
            writer.write_all(&u16::try_from(id.len())?.to_le_bytes())?;
            writer.write_all(id)?;
            writer.write_all(&row.to_le_bytes())?;
            writer.write_all(&Sha256::digest(line))?;
            Ok(())
        })?;
    if count != expected || digest != fs::read_to_string(previous.join("_build/corpus.sha256"))? {
        return Ok(None);
    }
    changes.total = new_count;
    changes.digest = new_digest;
    for mut writer in writers {
        writer.flush()?;
    }
    // All old rows must precede new rows, even for moves across windows.
    for i in 0..shards {
        let path = scratch.join(i.to_string());
        let after = scratch.join((i + shards).to_string());
        let mut input = BufReader::new(File::open(&path)?.chain(File::open(&after)?));
        let mut before = HashMap::new();
        let mut seen = HashSet::new();
        while !input.fill_buf()?.is_empty() {
            let mut header = [0; 3];
            input.read_exact(&mut header)?;
            let mut id = vec![0; u16::from_le_bytes([header[1], header[2]]) as usize];
            input.read_exact(&mut id)?;
            let id = String::from_utf8(id)?;
            let mut row = [0; 4];
            input.read_exact(&mut row)?;
            let mut hash = [0; 32];
            input.read_exact(&mut hash)?;
            if header[0] == 0 {
                if before.insert(id, hash).is_some() {
                    return Ok(None);
                }
            } else {
                if let Some(old) = before.remove(&id) {
                    if old != hash {
                        changes.rows.insert(u32::from_le_bytes(row));
                        changes.replaced.insert(id.clone());
                    }
                } else {
                    changes.added.insert(id.clone());
                    changes.rows.insert(u32::from_le_bytes(row));
                }
                if !seen.insert(id) || changes.rows.len() > MAX_CHANGES {
                    return Ok(None);
                }
            }
        }
        changes.deleted += before.len();
        if changes.deleted + changes.rows.len() > MAX_CHANGES {
            return Ok(None);
        }
        changes.replaced.extend(before.into_keys());
        drop(input);
        fs::remove_file(path)?;
        fs::remove_file(after)?;
    }
    Ok(Some(changes))
}

fn read(path: &Path) -> Result<Value> {
    Ok(serde_json::from_reader(File::open(path)?)?)
}

fn generation(m: &Value, number: usize) -> Value {
    let (path, manifest) = if number == 0 {
        (String::new(), "manifest.gen0000.min.json".to_owned())
    } else {
        let path = format!("gen-{number:04}/");
        (path.clone(), format!("{path}manifest.min.json"))
    };
    let mut entry = json!({"path":path,"manifest":manifest,"total":m["total"],"field_stats":m["field_stats"],"id_map":"docs/id-map.jsonl.gz","tombstones":[]});
    if m["local_id_map"] == true {
        entry.as_object_mut().unwrap().remove("id_map");
        entry["local_id_map"] = json!(true);
    }
    if let Some(format) = m.get("id_map_format") {
        entry["id_map_format"] = format.clone();
    }
    entry
}

fn tombstone(
    previous: &Path,
    generations: &mut [Value],
    changed: &HashSet<String>,
    added: &HashSet<String>,
) -> Result<bool> {
    let mut removed = HashSet::new();
    let mut collision = false;
    for g in generations {
        let mut deleted: HashSet<u32> = serde_json::from_value(g["tombstones"].clone())?;
        let map = previous
            .join(g["path"].as_str().unwrap())
            .join("docs/id-map.jsonl.gz");
        let mut count = 0;
        let compact = g["id_map_format"] == crate::docs::ORDINAL_MAP;
        ensure!(
            compact || g["id_map_format"].is_null(),
            "unknown ID map format"
        );
        scan(&map, |index, pair| {
            let id = if compact {
                pair.as_str().context("invalid ordinal ID map")?
            } else {
                ensure!(pair[1] == index, "invalid local document number");
                pair[0].as_str().context("invalid id map")?
            };
            // A new ID may collide with an unchanged block omitted from the join.
            if !deleted.contains(&index) && added.contains(id) {
                collision = true;
            }
            if !deleted.contains(&index) && changed.contains(id) {
                ensure!(removed.insert(id.to_owned()), "duplicate live id");
                deleted.insert(index);
            }
            count += 1;
            Ok(())
        })?;
        if g["total"] != count {
            return Ok(false);
        }
        let mut list = deleted.into_iter().collect::<Vec<_>>();
        list.sort_unstable();
        g["tombstones"] = json!(list);
    }
    Ok(!collision && removed.len() == changed.len())
}

fn link(source: &Path, target: &Path) -> Result<()> {
    if fs::hard_link(source, target).is_err() {
        fs::copy(source, target)?;
    }
    Ok(())
}
fn copy_objects(source: &Path, target: &Path, root: bool) -> Result<()> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "_build" || (root && (name == "manifest.json" || name == "manifest.min.json")) {
            continue;
        }
        let output = target.join(name);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_objects(&entry.path(), &output, false)?;
        } else {
            ensure!(kind.is_file(), "unsupported object inside previous index");
            link(&entry.path(), &output)?;
        }
    }
    Ok(())
}

// Match the reader's union semantics: maximum authority weight, summed
// count. A document number without its generation is ambiguous, so omit
// the direct hydration shortcut on all multi-generation shards.
fn merge_sidecar(base: &Path, delta: &Path, out: &Path, suggest: bool) -> Result<()> {
    let name = if suggest {
        "suggest.jsonl.gz"
    } else {
        "terms.jsonl.gz"
    };
    let mut a = Rows::open(base, name)?;
    let mut b = Rows::open(delta, name)?;
    let mut next_a = a.advance()?;
    let mut next_b = b.advance()?;
    let mut suggestions = if suggest {
        Some(Writer::create(
            out,
            crate::sidecar::name(delta) != "suggest.jsonl.gz",
        )?)
    } else {
        None
    };
    let mut terms = if !suggest {
        Some(GzEncoder::new(
            BufWriter::new(File::create(out.join(name))?),
            Compression::fast(),
        ))
    } else {
        None
    };
    fn key(item: &Value) -> Result<&str> {
        item.as_str()
            .or_else(|| item[0].as_str())
            .context("invalid routing key")
    }
    loop {
        let order = match (&next_a, &next_b) {
            (Some(x), Some(y)) => key(x)?.encode_utf16().cmp(key(y)?.encode_utf16()),
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (None, None) => break,
        };
        let mut result = if order == Ordering::Greater {
            next_b.take().unwrap()
        } else {
            next_a.take().unwrap()
        };
        if suggest {
            result[3] = json!(0);
            if order == Ordering::Equal {
                let other = next_b.take().unwrap();
                let weight = |x: &Value| x[1].as_u64().context("invalid authority weight");
                let count = |x: &Value| x[2].as_u64().context("invalid authority count");
                result[1] = json!(weight(&result)?.max(weight(&other)?));
                result[2] = json!(count(&result)? + count(&other)?);
            }
        }
        if let Some(w) = suggestions.as_mut() {
            w.push(
                key(&result)?,
                result[1].as_u64().context("weight")?,
                result[2].as_u64().context("count")?,
                0,
            )?;
        } else if let Some(w) = terms.as_mut() {
            serde_json::to_writer(&mut *w, &result)?;
            w.write_all(b"\n")?;
        }
        if order != Ordering::Greater {
            next_a = a.advance()?;
        }
        if order != Ordering::Less {
            next_b = b.advance()?;
        }
    }
    if let Some(w) = terms {
        w.finish()?.flush()?;
    }
    if let Some(w) = suggestions {
        w.finish()?;
    }
    Ok(())
}

fn merge_types(old: &Path, delta: &Path, out: &Path) -> Result<()> {
    let mut counts = BTreeMap::new();
    for dir in [old, delta] {
        let values = read(&dir.join("types.json"))?;
        for row in values.as_array().context("invalid types")? {
            let value = row["value"].as_str().context("invalid type")?;
            *counts.entry(value.to_owned()).or_insert(0u64) +=
                row["n"].as_u64().context("invalid type count")?;
        }
    }
    let types: Vec<_> = counts
        .into_iter()
        .map(|(value, n)| json!({"value":value,"label":value,"n":n}))
        .collect();
    fs::write(out.join("types.json"), serde_json::to_vec(&types)?)?;
    Ok(())
}

fn base_ready(
    dir: &Path,
    root: &Value,
    gens: &[Value],
    remote: bool,
    config: &Value,
) -> Result<bool> {
    if root["engine"] != "rangefind" || root["version"] != 1 || gens.is_empty() {
        return Ok(false);
    }
    for (n, g) in gens.iter().enumerate() {
        let expected = generation(g, n);
        if ["manifest", "path", "id_map"]
            .iter()
            .any(|&k| g[k] != expected[k])
            || !g["tombstones"].is_array()
        {
            return Ok(false);
        }
        let child = dir.join(expected["path"].as_str().unwrap());
        let path = if n == 0 && root["generations"].is_null() {
            "manifest.min.json"
        } else {
            expected["manifest"].as_str().unwrap()
        };
        let full = dir.join(path.replace(".min.json", ".json"));
        let min = dir.join(path);
        if !child.join("docs/id-map.jsonl.gz").is_file() || !full.is_file() || !min.is_file() {
            return Ok(false);
        }
        let full = read(&full)?;
        let min = read(&min)?;
        if full["total"] != g["total"]
            || full["local_id_map"] != min["local_id_map"]
            || min["local_id_map"] != g["local_id_map"]
            || full["id_map_format"] != min["id_map_format"]
            || min["id_map_format"] != g["id_map_format"]
            || (!g["id_map_format"].is_null() && g["id_map_format"] != crate::docs::ORDINAL_MAP)
            || full["built_at"] != min["built_at"]
            || !full["object_store"]["pack_table"].is_object()
        {
            return Ok(false);
        }
        // A pruned index may only be reused when the caller has verified
        // all immutable objects still exist in the target object store.
        if (min["features"]["adaptiveBitmapsV2"] == true && config["adaptiveBitmapsV2"] != true)
            || !crate::docs::reusable(&child, &min["docs"], config, remote)
            || (!remote && !child.join("terms/packs").is_dir())
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Build a fresh staged shard from the previous complete input and a new
/// corpus. Use the same frozen scoring statistics as the base. When a shard
/// was pruned, remoteBase may only be set by a publisher that has confirmed
/// remote availability of the previous immutable packs.
pub fn update(
    previous: &Path,
    old_corpus: &Path,
    fresh: &Path,
    output: &Path,
    config: &Value,
) -> Result<Value> {
    match try_update(previous, old_corpus, fresh, output, config)? {
        Some(m) => Ok(m),
        None => build(fresh, output, config),
    }
}

/// Return None without a full build when the base or diff is unsuitable.
/// Optional cross-region compaction can then retain the verified checkpoint.
pub fn try_update(
    previous: &Path,
    old_corpus: &Path,
    fresh: &Path,
    output: &Path,
    config: &Value,
) -> Result<Option<Value>> {
    let base = previous.join("_build");
    if !old_corpus.is_file()
        || !previous.join("manifest.min.json").is_file()
        || ![
            "terms.jsonl.gz",
            crate::sidecar::name(&base),
            "types.json",
            "corpus.sha256",
        ]
        .iter()
        .all(|name| base.join(name).is_file())
    {
        return Ok(None);
    }
    let root = read(&previous.join("manifest.min.json"))?;
    let mut gens = root["generations"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| vec![generation(&root, 0)]);
    let cap = config["maxGenerations"].as_u64().unwrap_or(6).max(1);
    if gens.len() as u64 >= cap
        || !base_ready(previous, &root, &gens, config["remoteBase"] == true, config)?
    {
        return Ok(None);
    }
    fs::create_dir_all(output)?;
    ensure!(
        fs::read_dir(output)?.next().is_none(),
        "expected empty staging directory"
    );
    ensure!(
        !output.canonicalize()?.starts_with(previous.canonicalize()?),
        "staging must be outside previous shard"
    );
    let tmp = tempfile::Builder::new()
        .prefix("rf-delta-")
        .tempdir_in(output.parent().context("missing staging parent")?)?;
    let work = tmp.path();
    let total = root["total"].as_u64().context("missing total")? as usize;
    let Some(diff) = changes(previous, old_corpus, fresh, total, work)? else {
        drop(tmp);
        return Ok(None);
    };
    let removed: usize = gens
        .iter()
        .map(|g| g["tombstones"].as_array().unwrap().len())
        .sum();
    // Deletion-only updates have no postings. Compact them, and account for
    // every deletion in mixed deltas in the same live-id map as replacements.
    let max_delta = config["maxDeltaRatio"].as_f64().unwrap_or(0.3);
    let max_deleted = config["maxDeletedRatio"].as_f64().unwrap_or(0.005);
    let documents = diff.total.max(1) as f64;
    let excessive = (diff.rows.is_empty() && diff.deleted > 0)
        || diff.rows.len() as f64 / documents > max_delta
        || diff.deleted as f64 / documents > max_deleted
        || (total >= 1000
            && (diff.replaced.len() + removed) * 4 > total + removed + diff.rows.len());
    if excessive
        || ((!diff.replaced.is_empty() || !diff.added.is_empty())
            && !tombstone(previous, &mut gens, &diff.replaced, &diff.added)?)
    {
        drop(tmp);
        return Ok(None);
    }
    let sidecars = output.join("_build");
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let (mut manifest, mut full) = if diff.rows.is_empty() {
        fs::create_dir(&sidecars)?;
        copy_objects(previous, output, true)?;
        for name in ["terms.jsonl.gz", crate::sidecar::name(&base), "types.json"] {
            link(&base.join(name), &sidecars.join(name))?;
        }
        (root, read(&previous.join("manifest.json"))?)
    } else {
        let path = work.join("delta.jsonl");
        let mut stream = BufWriter::new(File::create(&path)?);
        let mut verify = Sha256::new();
        scan_bytes(fresh, |row, line| {
            verify.update(line);
            verify.update(b"\n");
            if diff.rows.contains(&row) {
                stream.write_all(line)?;
                stream.write_all(b"\n")?;
            }
            Ok(())
        })?;
        stream.flush()?;
        drop(stream);
        ensure!(
            hex::encode(verify.finalize()) == diff.digest,
            "corpus changed during update"
        );
        let number = gens.len();
        let stage_dir = work.join(format!("gen-{number:04}"));
        let mut config = config.clone();
        if config["scoringStats"].as_str().is_none_or(str::is_empty) {
            let summary = work.join("stats.json");
            crate::stats(&[("fresh".into(), fresh.to_owned())], &summary)?;
            config["scoringStats"] = json!(summary);
        }
        config["osmDocs"] = Value::Null;
        config["docs"] = json!(diff.rows.len());
        let delta = build(&path, &stage_dir, &config)?;
        // A child generation without geo fields makes Rangefind's generational
        // reverse-geocode probe fail even though the base generation has geo.
        if root["features"]["geo"] == true && delta["features"]["geo"] != true {
            drop(tmp);
            return Ok(None);
        }
        fs::create_dir(&sidecars)?;
        copy_objects(previous, output, true)?;
        if gens.len() == 1 {
            for suffix in [".json", ".min.json"] {
                link(
                    &previous.join(format!("manifest{suffix}")),
                    &output.join(format!("manifest.gen0000{suffix}")),
                )?;
            }
        }
        let dir = output.join(format!("gen-{number:04}"));
        fs::rename(&stage_dir, &dir)?;
        gens.push(generation(&delta, number));
        let alive: usize = gens
            .iter()
            .map(|g| {
                g["total"].as_u64().unwrap() as usize - g["tombstones"].as_array().unwrap().len()
            })
            .sum();
        ensure!(alive == diff.total, "generational total mismatch");
        let new = dir.join("_build");
        merge_sidecar(&base, &new, &sidecars, false)?;
        merge_sidecar(&base, &new, &sidecars, true)?;
        merge_types(&base, &new, &sidecars)?;
        fs::remove_dir_all(new)?;
        let mut m = json!({"version":1,"engine":"rangefind","features":{"generations":true},"generations":gens,"total":alive});
        if crate::requires_v2_reader(&root) || crate::requires_v2_reader(&delta) {
            m["min_rangefind_version"] = json!(crate::RANGEFIND_V2_READER);
        } else if crate::requires_compact_reader(&root) || crate::requires_compact_reader(&delta) {
            m["min_rangefind_version"] = json!(crate::COMPACT_READER);
        }
        // Federation reads the public schema from each shard root. Do not
        // copy pack references or expose shortcuts unsupported by a child.
        for name in [
            "analysis",
            "numbers",
            "booleans",
            "geo",
            "fields",
            "sorts",
            "rankPrior",
            "search",
        ] {
            m[name] = root[name].clone();
        }
        for name in [
            "facetSummaryUint32",
            "docPages",
            "geoCapsules",
            "geoCategoryCells",
            "geo",
            "authority",
            "suggest",
            "mainIndexTypo",
            "docValues",
            "docValueSorted",
            "filterBitmaps",
            "facetDictionaries",
        ] {
            m["features"][name] =
                json!(root["features"][name] == true && delta["features"][name] == true);
        }
        (m.clone(), m)
    };
    fs::write(sidecars.join("corpus.sha256"), diff.digest)?;
    for m in [&mut manifest, &mut full] {
        m["meta"] = metadata(config);
        m["built_at"] = json!(now);
    }
    fs::write(output.join("manifest.json"), serde_json::to_vec(&full)?)?;
    fs::write(
        output.join("manifest.min.json"),
        serde_json::to_vec(&manifest)?,
    )?;
    Ok(Some(manifest))
}

/// Migrate an unpromoted single-generation checkpoint. Link the untouched
/// artifacts into a fresh sibling, and never write through a shared inode.
/// Document ordinals are valid only for the identical, ordered input stream.
pub fn regroup(previous: &Path, input: &Path, output: &Path) -> Result<Value> {
    let mut m = read(&previous.join("manifest.min.json"))?;
    let mut full = read(&previous.join("manifest.json"))?;
    ensure!(
        m["generations"].is_null()
            && m["features"]["geoCapsules"] != true
            && m["docs"]["pointers"].is_object()
            && m["docs"] == full["docs"]
            && m["built_at"] == full["built_at"]
            && m["total"] == full["total"],
        "not a single dense checkpoint"
    );
    ensure!(
        fs::read_dir(output)?.next().is_none()
            && !output.canonicalize()?.starts_with(previous.canonicalize()?),
        "expected an empty sibling directory"
    );
    for item in fs::read_dir(previous)? {
        let item = item?;
        let name = item.file_name();
        if name == "docs" || name == "manifest.json" || name == "manifest.min.json" {
            continue;
        }
        ensure!(item.file_type()?.is_dir(), "unexpected checkpoint artifact");
        copy_objects(&item.path(), &output.join(name), false)?;
    }
    ensure!(
        !output.join("_build/pointers").try_exists()?,
        "unfinished checkpoint"
    );
    let mut docs = crate::docs::Docs::new(output, &json!({"docPageSize":8}))?;
    let mut corpus = Sha256::new();
    let mut count = 0;
    scan_bytes(input, |i, line| {
        corpus.update(line);
        corpus.update(b"\n");
        let doc: Value = serde_json::from_slice(line)?;
        docs.add(&crate::docs::payload(&doc, i)?, i)?;
        count += 1;
        Ok(())
    })?;
    ensure!(
        m["total"] == count
            && hex::encode(corpus.finalize())
                == fs::read_to_string(previous.join("_build/corpus.sha256"))?,
        "snapshot does not match the saved document order"
    );
    let pages = docs.finish(output, count)?;
    for manifest in [&mut m, &mut full] {
        manifest["docs"] = pages.clone();
        manifest["features"]["docPages"] = json!(true);
        manifest["features"]["denseDocPointers"] = json!(false);
    }
    full["object_store"]["pack_table"]["docs"] = json!([]);
    full["object_store"]["pack_table"]["docPages"] =
        pages["pages"]["pointers"]["pack_table"].clone();
    fs::write(output.join("manifest.json"), serde_json::to_vec(&full)?)?;
    fs::write(output.join("manifest.min.json"), serde_json::to_vec(&m)?)?;
    Ok(m)
}

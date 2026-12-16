//! Keep durable upload checkpoints separate from evidence that a search
//! generation is reachable through the public root.
use super::*;

fn uploaded(row: &Value, field: &str) -> bool {
    row["builtFingerprint"].is_string()
        && row[field] == row["builtFingerprint"]
        && (row["builtCorpusKey"].is_null() || row["builtCorpusKey"] == row["corpusKey"])
}

// At startup recover verified publications even if the last process exited
// between replacing the remote roots and writing its local checkpoint.
pub(super) fn observe(db: &mut Value, live: &Value, root: &Path) -> Result<()> {
    let shards = live["shards"].as_array().context("missing root shards")?;
    let mut fingerprints = json!({});
    let mut ids = Vec::new();
    for shard in shards {
        let k = shard["id"]
            .as_str()
            .filter(|k| valid_id(k))
            .context("invalid region id")?;
        ids.push(k);
        let row = &db["regions"][k];
        if row["docs"] != shard["total"] || shard["path"] != format!("shards/{k}/") {
            continue;
        }
        let canonical = shard["manifest"] == "manifest.min.json";
        let dir = root.join("shards").join(k);
        if (canonical && uploaded(row, "uploadedFingerprint"))
            || (!canonical
                && (uploaded(row, "stagedFingerprint") || uploaded(row, "uploadedFingerprint"))
                && read(&dir.join("_build/identity.json"))
                    .is_ok_and(|v| v == row["builtFingerprint"])
                && fs::read(dir.join("manifest.min.json")).is_ok_and(|bytes| {
                    shard["manifest"] == format!("manifest.{}.min.json", &hash(bytes)[..24])
                }))
        {
            fingerprints[k] = row["builtFingerprint"].clone();
        }
    }
    db["publishedRoot"] = json!({"shards":ids.len(),"regionIds":ids,"documents":live["total"],"liveFingerprints":fingerprints});
    db["rootPublishedAt"] = live["built_at"].clone();
    Ok(())
}

// Called only after verifying both roots and the versioned shard. Never
// advance uploadedFingerprint here: final metadata still has to be published.
pub(super) fn streamed(db: &mut Value, k: &str, live: &Value) {
    db["publishedRoot"]["documents"] = live["total"].clone();
    db["rootPublishedAt"] = live["built_at"].clone();
    db["publishedRoot"]["liveFingerprints"][k] = db["regions"][k]["builtFingerprint"].clone();
}

pub(super) fn render(
    db: &Value,
    regions: &[Value],
    profiles: &[String],
    endpoints: Value,
) -> Value {
    let entries = &db["regions"];
    let count = |k: &str| {
        regions
            .iter()
            .filter(|r| entries[id(r)][k].is_string())
            .count()
    };
    let total = regions.len();
    let built = count("builtFingerprint");
    let acquired = count("corpusKey");
    let mut road_total = 0;
    let mut road_built = 0;
    let mut road_uploaded = 0;
    let mut unavailable = 0;
    for region in regions {
        if region["roadIndexes"] == false {
            continue;
        }
        for profile in profiles {
            road_total += 1;
            let road = &entries[id(region)]["roadIndexes"][profile];
            unavailable += usize::from(road["unavailable"] == true);
            road_built += usize::from(road["builtFingerprint"].is_string());
            road_uploaded += usize::from(road["uploadedFingerprint"].is_string());
        }
    }
    let mut status = json!({"schemaVersion":1,"generatedAt":now(),"run":db["run"],
   "index":{"phase":db["run"]["phase"],"totalRegions":total,"acquiredRegions":acquired,"builtShards":built,
     "acquisitionPercent":acquired*100/total.max(1)},
   "roadIndexes":{"enabled":!profiles.is_empty(),"profiles":profiles,"total":road_total,"built":road_built,"uploaded":road_uploaded,"unavailable":unavailable,"catalogEntries":db["roadCatalogPublishedCount"],"catalogPublishedAt":db["roadCatalogPublishedAt"]},
   "endpoints":endpoints});
    update(&mut status, db, regions);
    status
}

fn update(status: &mut Value, db: &Value, regions: &[Value]) {
    let mut staged = 0;
    let mut canonical = 0;
    let mut transferred = 0;
    let mut refreshed = 0usize;
    let mut pending = Vec::new();
    let mut latest = None;
    let published = &db["publishedRoot"];
    let done = &db["session"]["done"];
    for region in regions {
        let k = id(region);
        let row = &db["regions"][k];
        let pack = uploaded(row, "stagedFingerprint");
        let metadata = uploaded(row, "uploadedFingerprint");
        staged += usize::from(pack);
        canonical += usize::from(metadata);
        transferred += usize::from(pack || metadata);
        if (pack || metadata) && published["liveFingerprints"][k] == row["builtFingerprint"] {
            if !done.is_object() || done[k] == true {
                refreshed += 1;
            }
            if let Some(dt) = row["pbfLastModified"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc2822(s).ok())
            {
                latest = latest.max(Some(dt));
            }
        }
        let waiting = if done.is_object() {
            done[k] != true
        } else {
            row["corpusKey"].is_null()
        };
        if waiting && pending.len() < 10 {
            pending.push(k);
        }
    }
    let total = regions.len().max(1);
    let index = &mut status["index"];
    index["uploadedShards"] = json!(transferred);
    index["canonicalUploadedShards"] = json!(canonical);
    index["stagedShards"] = json!(staged);
    index["refreshedShards"] = json!(refreshed);
    index["refreshPercent"] = json!(refreshed * 100 / total);
    index["publishedShards"] = json!(published["shards"].as_u64().unwrap_or(0));
    index["publishedDocuments"] = json!(published["documents"].as_u64().unwrap_or(0));
    index["lastPublishedAt"] = db["rootPublishedAt"].clone();
    index["publicationPercent"] =
        json!(published["shards"].as_u64().unwrap_or(0) * 100 / total as u64);
    index["nextPendingRegions"] = json!(pending);
    index["latestDataAt"] = json!(latest.map(|dt| dt.to_rfc3339()));
    status["run"]["state"] = db["run"]["status"].clone();
}

// A running older binary owns the index lock. Reconcile only the public
// status object, guarded by both its ETag and the identity of that process.
pub(crate) fn sync(args: &Options, pid: u32, page: bool) -> Result<()> {
    let root = args.work.join("public/rangefind");
    let mut db = read(&args.work.join("native-v1/state.json"))?;
    ensure!(
        pid > 0 && db["run"]["pid"] == pid && db["partial"] != true,
        "worker changed"
    );
    let config = read(&args.config)?;
    let regions = config["regions"].as_array().context("missing regions")?;
    ensure!(
        regions
            .iter()
            .all(|r| r["id"].as_str().is_some_and(valid_id)),
        "invalid region"
    );
    let previous = read(&root.join("status.json"))?;
    ensure!(
        previous["run"]["pid"] == pid
            && previous["index"]["totalRegions"] == regions.len()
            && !regions.is_empty(),
        "stale local status"
    );
    let store = Store::connect()?;
    let before = store.previous("status.json")?;
    let remote: Value =
        serde_json::from_slice(before.bytes.as_deref().context("missing remote status")?)?;
    ensure!(
        remote["run"]["pid"] == pid && remote["run"]["startedAt"] == db["run"]["startedAt"],
        "different remote worker"
    );
    let manifest = |name| -> Result<Value> {
        Ok(serde_json::from_slice(
            &store.previous(name)?.bytes.context("missing root")?,
        )?)
    };
    let live = manifest("manifest.min.json")?;
    ensure!(
        live == manifest("manifest.json")?,
        "root publication in progress"
    );
    observe(&mut db, &live, &root)?;
    let profiles: Vec<String> =
        serde_json::from_value(previous["roadIndexes"]["profiles"].clone())?;
    let status = render(&db, regions, &profiles, previous["endpoints"].clone());
    ensure!(
        read(&args.work.join("native-v1/state.json"))?["run"] == db["run"],
        "progress changed"
    );
    store.commit("status.json", serde_json::to_vec(&status)?, before)?;
    if page {
        let old = store.previous("index.html")?;
        store.commit("index.html", render_page(&status)?, old)?;
    }
    println!(
        "{} uploaded, {} refreshed, {} documents",
        status["index"]["uploadedShards"],
        status["index"]["refreshedShards"],
        status["index"]["publishedDocuments"]
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_matches_the_live_manifest_not_just_the_document_count() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("shards/a");
        save(&file.join("_build/identity.json"), &json!("a1"))?;
        bytes(&file.join("manifest.min.json"), b"abc")?;
        let mut db = json!({
            "run":{"status":"running"}, "session":{"done":{"a":true,"b":true}},
            "regions":{
                "a":{"docs":5,"builtFingerprint":"a1","stagedFingerprint":"a1"},
                "b":{"docs":3,"builtFingerprint":"b1","uploadedFingerprint":"b1","stagedFingerprint":"b1"},
                "c":{"docs":6,"builtFingerprint":"c2","uploadedFingerprint":"c1"}
            }
        });
        let mut root = json!({"total":14,"built_at":"2026-12-15T01:00:00Z","shards":[
            {"id":"a","total":5,"path":"shards/a/","manifest":"manifest.older.min.json"},
            {"id":"b","total":3,"path":"shards/b/","manifest":"manifest.min.json"},
            {"id":"c","total":6,"path":"shards/c/","manifest":"manifest.min.json"}
        ]});
        let mut status = json!({});
        let regions = root["shards"].as_array().unwrap().clone();
        observe(&mut db, &root, dir.path())?;
        update(&mut status, &db, &regions);
        assert_eq!(status["index"]["uploadedShards"], 2);
        assert_eq!(status["index"]["refreshedShards"], 1);
        assert_eq!(status["index"]["publishedShards"], 3);
        assert_eq!(status["index"]["nextPendingRegions"], json!(["c"]));
        root["shards"][0]["manifest"] = json!(format!("manifest.{}.min.json", &hash(b"abc")[..24]));
        observe(&mut db, &root, dir.path())?;
        update(&mut status, &db, &regions);
        assert_eq!(status["index"]["refreshedShards"], 2);
        assert_eq!(status["index"]["refreshPercent"], 66);
        assert_eq!(status["index"]["canonicalUploadedShards"], 1);
        assert_eq!(status["index"]["publishedDocuments"], 14);
        assert_eq!(status["index"]["lastPublishedAt"], root["built_at"]);
        db["regions"]["a"]["builtCorpusKey"] = json!("old");
        db["regions"]["a"]["corpusKey"] = json!("new");
        update(&mut status, &db, &regions);
        assert_eq!(status["index"]["uploadedShards"], 1);
        assert_eq!(status["index"]["refreshedShards"], 1);
        Ok(())
    }

    #[test]
    fn streaming_never_promotes_a_checkpoint_or_double_counts_on_finalization() {
        let mut db = json!({"run":{"status":"running"},"publishedRoot":{"shards":1,"documents":5},
            "session":{"done":{"a":true}},
            "regions":{"a":{"docs":6,"builtFingerprint":"id","stagedFingerprint":"id"}}});
        let mut status = json!({});
        let regions = vec![json!({"id":"a"})];
        update(&mut status, &db, &regions);
        assert_eq!(status["index"]["uploadedShards"], 1);
        assert_eq!(status["index"]["refreshedShards"], 0);
        streamed(&mut db, "a", &json!({"total":6,"built_at":"now"}));
        update(&mut status, &db, &regions);
        assert_eq!(status["index"]["refreshedShards"], 1);
        assert_eq!(status["index"]["publishedDocuments"], 6);
        assert!(db["regions"]["a"]["uploadedFingerprint"].is_null());
        db["regions"]["a"]["uploadedFingerprint"] = json!("id");
        db["regions"]["a"]["stagedFingerprint"] = Value::Null;
        db["session"] = Value::Null;
        update(&mut status, &db, &regions);
        assert_eq!(status["index"]["uploadedShards"], 1);
        assert_eq!(status["index"]["refreshPercent"], 100);
    }
}

// Keep the dated publication snapshot separate from the browser's live progress.
pub(super) fn render_page(status: &Value) -> Result<Vec<u8>> {
    let html = fs::read_to_string("public/index.html")?;
    Ok(with_snapshot(&html, status).into_bytes())
}

fn with_snapshot(html: &str, status: &Value) -> String {
    let index = &status["index"];
    let Some(date) = index["lastPublishedAt"]
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
    else {
        return html.to_owned();
    };
    let (Some(count), Some(shards)) = (
        index["publishedDocuments"].as_u64(),
        index["publishedShards"].as_u64(),
    ) else {
        return html.to_owned();
    };
    html.replace(
        r#"<p id="snapshot">"#,
        &format!(
            r#"<p id="snapshot">Published {} UTC · {count} documents across {shards} shards. "#,
            date.to_utc().format("%Y-%m-%d %H:%M")
        ),
    )
}

#[test]
fn snapshot_uses_published_counts_only() {
    let html = include_str!("../../../public/index.html");
    assert_eq!(with_snapshot(html, &json!({})), html);
    let status = json!({"index":{"publishedDocuments":123,"publishedShards":2,"uploadedShards":9,"lastPublishedAt":"2026-12-15T23:00:00-05:00"}});
    assert!(with_snapshot(html, &status)
        .contains("Published 2026-12-16 04:00 UTC · 123 documents across 2 shards"));
}

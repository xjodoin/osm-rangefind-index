//! Repair only routing metadata. Never replace a newer shard descriptor or
//! change the active session. Keep verified bounds when assembling the final
//! canonical root from the very same compact manifest.
use super::*;

const CACHE: &str = "_build/geo-coverage.json";

pub(super) fn reuse(dir: &Path, shard: &mut Value, manifest: &Value) -> Result<()> {
    if !manifest["generations"].is_null() || !dir.join(CACHE).try_exists()? {
        return Ok(());
    }
    let cached = read(&dir.join(CACHE))?;
    if cached["manifestSha256"] == hash(fs::read(dir.join("manifest.min.json"))?)
        && cached["checksum"] == digest(&cached["boxes"])
        && cached["boxes"]
            .as_array()
            .is_some_and(|v| !v.is_empty() && v.len() <= 8)
    {
        shard["geo_coverage"] = cached["boxes"].clone();
    }
    Ok(())
}

pub(crate) fn refresh_coverage(
    work: &Path,
    base: &str,
    regions: &[String],
    upload: bool,
) -> Result<()> {
    ensure!(regions.iter().all(|k| valid_id(k)), "invalid region");
    let store = Store::connect()?;
    let pair = (
        store.previous("manifest.json")?,
        store.previous("manifest.min.json")?,
    );
    let original = pair.1.bytes.as_deref().context("missing root")?;
    let mut root: Value = serde_json::from_slice(original)?;
    ensure!(
        serde_json::from_slice::<Value>(pair.0.bytes.as_deref().context("missing full root")?)?
            == root,
        "root mismatch"
    );
    let before = root.clone();
    coverage::update(&mut root, base, regions.to_vec())?;
    let mut entries = Vec::new();
    for s in root["shards"].as_array().context("missing shards")? {
        let k = id(s);
        if !regions.iter().any(|r| r == k) {
            continue;
        }
        ensure!(
            s["path"] == format!("shards/{k}/"),
            "noncanonical shard path"
        );
        let dir = work.join("public/rangefind/shards").join(k);
        let sha = hash(fs::read(dir.join("manifest.min.json"))?);
        ensure!(
            s["manifest"] == format!("manifest.{}.min.json", &sha[..24]),
            "stale local shard {k}"
        );
        let boxes = &s["geo_coverage"];
        entries.push((
            dir.join(CACHE),
            json!({"manifestSha256":sha,"boxes":boxes,"checksum":digest(boxes)}),
        ));
    }
    ensure!(entries.len() == regions.len(), "region count mismatch");
    if upload {
        running()?;
        if before != root {
            root["built_at"] = json!(now());
            let next = serde_json::to_vec(&root)?;
            store.root(next.clone(), pair)?;
            for key in ["manifest.min.json", "manifest.json"] {
                ensure!(
                    store.previous(key)?.bytes.as_ref() == Some(&next),
                    "coverage readback mismatch"
                );
            }
        }
        for (file, data) in entries {
            save(&file, &data)?;
        }
    }
    eprintln!("Verified {} coverage sets, upload={upload}", regions.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reuse_is_bound_to_one_leaf() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let leaf = json!({"total":2});
        save(&dir.join("manifest.min.json"), &leaf)?;
        let boxes = json!([[0, 0, 1, 1]]);
        save(
            &dir.join(CACHE),
            &json!({"manifestSha256":digest(&leaf),"boxes":boxes,"checksum":digest(&boxes)}),
        )?;
        let mut s = json!({});
        reuse(dir, &mut s, &leaf)?;
        assert_eq!(s["geo_coverage"], boxes);
        let mut s = json!({});
        reuse(dir, &mut s, &json!({"generations":[{}]}))?;
        assert!(s["geo_coverage"].is_null());
        let changed = json!({"total":3});
        save(&dir.join("manifest.min.json"), &changed)?;
        reuse(dir, &mut s, &changed)?;
        assert!(s["geo_coverage"].is_null());
        Ok(())
    }
}

//! Immutable packs go first. Only promote a manifest when its dependencies
//! are durable. Compare-and-swap short public roots against the observed ETag.
use anyhow::{ensure, Context, Result};
use futures::TryStreamExt;
use md5::{Digest, Md5};
use object_store::{
    aws::AmazonS3Builder, path::Path as Key, Attribute, Attributes, ObjectStore, PutMode,
    PutOptions, UpdateVersion,
};
use rayon::prelude::*;
use serde_json::Value;
use std::{env, fs, path::Path, sync::Arc};
use tokio::runtime::Runtime;
use walkdir::WalkDir;

#[derive(Clone, Copy, PartialEq)]
pub enum Tree {
    All,
    SearchPacks,
    SearchMetadata,
}

pub struct Store {
    pub(crate) backend: Arc<dyn ObjectStore>,
    pub(crate) prefix: Key,
    pub(crate) rt: Runtime,
    pool: rayon::ThreadPool,
}
pub struct Previous {
    pub bytes: Option<Vec<u8>>,
    mode: PutMode,
}
impl Store {
    pub fn connect() -> Result<Self> {
        let env = |k: &str| {
            env::var(k)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .with_context(|| format!("Missing {k}"))
        };
        let endpoint = env("R2_ENDPOINT")?;
        ensure!(
            endpoint.starts_with("https://"),
            "R2 endpoint must be HTTPS"
        );
        let backend = AmazonS3Builder::new()
            .with_bucket_name(env("R2_BUCKET")?)
            .with_endpoint(endpoint)
            .with_region("auto")
            .with_virtual_hosted_style_request(false)
            .with_access_key_id(env("R2_ACCESS_KEY_ID")?)
            .with_secret_access_key(env("R2_SECRET_ACCESS_KEY")?)
            .build()?;
        let prefix = env::var("R2_PREFIX").unwrap_or_default();
        Self::new(Arc::new(backend), prefix.trim_matches('/'))
    }
    pub(crate) fn new(backend: Arc<dyn ObjectStore>, prefix: &str) -> Result<Self> {
        let n = env::var("R2_REQUEST_CONCURRENCY")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(4)
            .clamp(1, 8);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let pool = rayon::ThreadPoolBuilder::new().num_threads(n).build()?;
        Ok(Self {
            backend,
            prefix: Key::parse(prefix)?,
            rt,
            pool,
        })
    }
    pub(crate) fn key(&self, path: &str) -> Result<Key> {
        ensure!(
            !path.starts_with('/') && !path.is_empty() && !path.contains('\\'),
            "Invalid object path"
        );
        let p = Key::parse(path)?;
        Ok(if self.prefix.as_ref().is_empty() {
            p
        } else {
            Key::parse(format!("{}/{}", self.prefix, p))?
        })
    }
    pub fn previous(&self, key: &str) -> Result<Previous> {
        let path = self.key(key)?;
        self.rt.block_on(async {
            match self.backend.get(&path).await {
                Ok(r) => {
                    let tag = r.meta.e_tag.clone().context("Missing object ETag")?;
                    Ok(Previous {
                        bytes: Some(r.bytes().await?.to_vec()),
                        mode: PutMode::Update(UpdateVersion {
                            e_tag: Some(tag),
                            version: None,
                        }),
                    })
                }
                Err(object_store::Error::NotFound { .. }) => Ok(Previous {
                    bytes: None,
                    mode: PutMode::Create,
                }),
                Err(e) => Err(e.into()),
            }
        })
    }
    fn put(&self, path: &str, data: Vec<u8>, mode: PutMode) -> Result<()> {
        crate::running()?;
        let key = self.key(path)?;
        let mut attributes = Attributes::new();
        let content = if path.ends_with(".json") {
            "application/json"
        } else if path.ends_with(".html") {
            "text/html; charset=utf-8"
        } else {
            "application/octet-stream"
        };
        attributes.insert(Attribute::ContentType, content.into());
        let immutable = (path.ends_with(".bin") || path.ends_with(".bin.gz"))
            && path
                .split('.')
                .any(|s| s.len() >= 24 && s.bytes().all(|c| c.is_ascii_hexdigit()));
        attributes.insert(
            Attribute::CacheControl,
            if immutable {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            }
            .into(),
        );
        self.rt
            .block_on(self.backend.put_opts(
                &key,
                data.into(),
                PutOptions {
                    mode,
                    attributes,
                    ..Default::default()
                },
            ))
            .with_context(|| format!("Uploading {path}"))?;
        Ok(())
    }
    pub fn commit(&self, path: &str, data: Vec<u8>, before: Previous) -> Result<()> {
        if before.bytes.as_deref() == Some(data.as_slice()) {
            return Ok(());
        }
        self.put(path, data, before.mode)
    }
    pub fn send(&self, path: &str, data: Vec<u8>) -> Result<()> {
        self.put(path, data, PutMode::Overwrite)
    }
    // One paginated listing per prefix avoids a HEAD for every pack.
    fn sizes(&self, prefix: &str) -> Result<std::collections::HashMap<String, u64>> {
        Ok(self
            .inventory(prefix)?
            .into_iter()
            .map(|(k, (n, _))| (k, n))
            .collect())
    }
    pub(crate) fn inventory(
        &self,
        prefix: &str,
    ) -> Result<std::collections::BTreeMap<String, (u64, Option<String>)>> {
        let parent = self.key(prefix)?;
        let stem = format!("{parent}/");
        self.rt.block_on(async {
            let mut items = self.backend.list(Some(&parent));
            let mut sizes = std::collections::BTreeMap::new();
            while let Some(item) = items.try_next().await? {
                crate::running()?;
                let key = item
                    .location
                    .as_ref()
                    .strip_prefix(&stem)
                    .context("prefix mismatch")?;
                sizes.insert(key.to_owned(), (item.size, item.e_tag));
            }
            Ok(sizes)
        })
    }
    // Only immutable named objects may be skipped on a size match. A
    // successful PUT plus a fresh listing is required for newly sent files.
    fn sync_packs(&self, prefix: &str, files: &[(std::path::PathBuf, String)]) -> Result<()> {
        let stem = format!("{prefix}/");
        let sizes = self.sizes(prefix)?;
        let mut pending = Vec::new();
        for (file, key) in files {
            let rel = key.strip_prefix(&stem).context("pack outside prefix")?;
            let len = file.metadata()?.len();
            let immutable = rel
                .split('.')
                .any(|part| part.len() == 24 && part.bytes().all(|b| b.is_ascii_hexdigit()));
            if !immutable || sizes.get(rel) != Some(&len) {
                pending.push((file, key, rel, len));
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        self.pool.install(|| {
            pending
                .par_iter()
                .try_for_each(|(file, key, _, _)| self.send(key, fs::read(file)?))
        })?;
        let after = self.sizes(prefix)?;
        for (_, key, rel, len) in pending {
            ensure!(after.get(rel) == Some(&len), "incomplete upload of {key}");
        }
        Ok(())
    }
    // A matching object key is necessary but insufficient. Only skip a
    // single-part PUT if the remote length and digest agree with local bytes.
    // Opaque, missing or multipart ETags take the normal upload path.
    fn matches_pack(data: &[u8], remote: Option<&(u64, Option<String>)>) -> bool {
        let Some((size, Some(tag))) = remote else {
            return false;
        };
        if data.is_empty() || *size != data.len() as u64 {
            return false;
        }
        let tag = tag
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(tag);
        tag.len() == 32 && hex::encode(Md5::digest(data)).eq_ignore_ascii_case(tag)
    }

    fn sync_search(&self, prefix: &str, files: &[(std::path::PathBuf, String)]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let stem = format!("{prefix}/");
        let known = self.inventory(prefix)?;
        let reused = self.pool.install(|| {
            files
                .par_iter()
                .map(|(path, key)| -> Result<u64> {
                    crate::running()?;
                    let rel = key
                        .strip_prefix(&stem)
                        .context("pack outside search prefix")?;
                    let data = fs::read(path)?;
                    if Self::matches_pack(&data, known.get(rel)) {
                        return Ok(data.len() as u64);
                    }
                    self.send(key, data)?;
                    Ok(0)
                })
                .try_reduce(|| 0, |a, b| Ok(a + b))
        })?;
        if reused > 0 {
            eprintln!(
                "[{}] reused {reused} remote bytes in {prefix}",
                crate::now()
            );
        }
        // The mandatory post-upload inventory and reader probe are in verify::shard.
        Ok(())
    }
    pub fn upload_files(&self, dir: &Path, prefix: &str, keys: &[String]) -> Result<()> {
        let mut files = vec![];
        for key in keys {
            self.key(key)?;
            files.push((dir.join(key), key.clone()));
        }
        self.sync_packs(prefix, &files)
    }
    pub fn tree(&self, dir: &Path, prefix: &str) -> Result<()> {
        self.upload_tree(dir, prefix, Tree::All)
    }
    pub fn upload_tree(&self, dir: &Path, prefix: &str, mode: Tree) -> Result<()> {
        let mut files = Vec::new();
        let mut manifests = Vec::new();
        for item in WalkDir::new(dir)
            .into_iter()
            .filter_entry(|e| e.file_name() != "_build")
        {
            let file = item?;
            ensure!(!file.file_type().is_symlink(), "symlink inside output");
            if !file.file_type().is_file() {
                continue;
            }
            let relative = file
                .path()
                .strip_prefix(dir)?
                .to_str()
                .context("invalid output name")?
                .replace('\\', "/");
            // The shared base pair lives at a pinned sibling URL. Keep the
            // local mirrors out of the previous UK generation's namespace.
            if mode == Tree::SearchMetadata
                && prefix == crate::pipeline::shared::CHILD
                && matches!(
                    relative.as_str(),
                    "manifest.gen0000.json" | "manifest.gen0000.min.json"
                )
                && crate::pipeline::shared::pinned(
                    prefix,
                    &crate::read(&dir.join("manifest.min.json"))?["generations"][0],
                )?
                .is_some()
            {
                continue;
            }
            if mode == Tree::SearchMetadata && relative.ends_with("docs/id-map.jsonl.gz") {
                // Only the native builder uses these local update maps. Keep
                // publishing legacy maps when referenced by legacy manifests.
                let base = relative.strip_suffix("docs/id-map.jsonl.gz").unwrap();
                let file = if base.is_empty() && dir.join("manifest.gen0000.min.json").exists() {
                    dir.join("manifest.gen0000.min.json")
                } else {
                    dir.join(base).join("manifest.min.json")
                };
                if crate::read(&file)?["local_id_map"] == true {
                    continue;
                }
            }
            if mode != Tree::All {
                // Only immutable packs may coexist with a still-live older
                // manifest. The ID maps and generation manifests can change.
                let name = relative.rsplit('/').next().unwrap();
                let pack = name
                    .strip_suffix(".bin.gz")
                    .or_else(|| name.strip_suffix(".bin"))
                    .and_then(|s| s.rsplit('.').next())
                    .is_some_and(|s| s.len() == 24 && s.bytes().all(|b| b.is_ascii_hexdigit()));
                let metadata = (name.starts_with("manifest") && name.ends_with(".json"))
                    || relative.ends_with("docs/id-map.jsonl.gz");
                ensure!(pack || metadata, "unrecognized search artifact {relative}");
                if pack != (mode == Tree::SearchPacks) {
                    continue;
                }
            }
            let key = format!("{prefix}/{relative}");
            let f = (file.path().to_owned(), key);
            if relative.ends_with(".json") {
                let order = match relative.as_str() {
                    "manifest.min.json" => 2,
                    "manifest.json" => 1,
                    _ => 0,
                };
                manifests.push((order, f));
            } else {
                files.push(f);
            }
        }
        // An unchanged generational delta may reuse every remote pack.
        ensure!(
            mode != Tree::All || !files.is_empty(),
            "no content in {}",
            dir.display()
        );
        if mode == Tree::SearchMetadata {
            ensure!(
                [1, 2]
                    .iter()
                    .all(|order| manifests.iter().any(|m| &m.0 == order)),
                "missing shard manifests"
            );
        }
        if mode == Tree::SearchPacks {
            self.sync_search(prefix, &files)?;
        } else if mode == Tree::All && prefix.starts_with("routes/") {
            self.sync_packs(prefix, &files)?;
        } else {
            self.pool.install(|| {
                files
                    .par_iter()
                    .try_for_each(|(p, k)| self.send(k, fs::read(p)?))
            })?;
        }
        manifests.sort_by_key(|(n, _)| *n);
        for (_, (p, k)) in manifests {
            self.send(&k, fs::read(p)?)?;
        }
        Ok(())
    }
    pub fn root(&self, bytes: Vec<u8>, before: (Previous, Previous)) -> Result<()> {
        let (full, compact) = before;
        let old = full.bytes.clone();
        self.commit("manifest.json", bytes.clone(), full)?;
        if let Err(err) = self.commit("manifest.min.json", bytes.clone(), compact) {
            // Roll back only our own write. A concurrent successful publisher wins.
            let current = self.previous("manifest.json")?;
            if current.bytes.as_ref() == Some(&bytes) {
                if let Some(old) = old {
                    self.commit("manifest.json", old, current)?;
                }
            }
            return Err(err);
        }
        Ok(())
    }
    pub fn verify_coverage(&self, previous: &Previous, ids: &[String]) -> Result<()> {
        if let Some(data) = &previous.bytes {
            let manifest: Value = serde_json::from_slice(data)?;
            let shards = manifest["shards"]
                .as_array()
                .context("invalid remote manifest")?;
            for shard in shards {
                let id = shard["id"].as_str().context("invalid public shard")?;
                ensure!(
                    ids.iter().any(|s| s == id),
                    "refusing to drop live shard {id}"
                );
            }
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn memory() -> Store {
        Store::new(Arc::new(object_store::memory::InMemory::new()), "index").unwrap()
    }
    #[test]
    fn staging_rejects_unexpected_files_without_replacing_live_metadata() -> Result<()> {
        let store = memory();
        let dir = tempfile::tempdir()?;
        let key = "shards/q/manifest.min.json";
        store.send(key, b"old".to_vec())?;
        fs::write(dir.path().join("manifest.min.json"), b"new")?;
        fs::write(dir.path().join("mutable.bin"), b"unknown")?;
        assert!(store
            .upload_tree(dir.path(), "shards/q", Tree::SearchPacks)
            .is_err());
        assert_eq!(store.previous(key)?.bytes.unwrap(), b"old");
        assert!(store.previous("shards/q/mutable.bin")?.bytes.is_none());
        Ok(())
    }
    #[test]
    fn search_pack_reuse_requires_exact_bytes_and_a_single_part_tag() {
        let data = b"hello";
        let md5 = "5d41402abc4b2a76b9719d911017c592";
        let matches = |n, tag: &str| Store::matches_pack(data, Some(&(n, Some(tag.into()))));
        assert!(matches(5, md5));
        assert!(matches(5, &format!("\"{md5}\"")));
        assert!(!matches(6, md5));
        assert!(!matches(5, "5d41402abc4b2a76b9719d911017c590"));
        assert!(!matches(5, &format!("{md5}-2")));
        assert!(!Store::matches_pack(data, None));
        assert!(!Store::matches_pack(data, Some(&(5, None))));
    }
    #[test]
    fn search_upload_repairs_same_size_corruption() -> Result<()> {
        let s = memory();
        let d = tempfile::tempdir()?;
        let key = "0000.2cf24dba5fb0a30e26e83b2a.bin.gz";
        let path = format!("shards/q/{key}");
        fs::write(d.path().join(key), b"hello")?;
        s.send(&path, b"wrong".to_vec())?;
        s.upload_tree(d.path(), "shards/q", Tree::SearchPacks)?;
        assert_eq!(s.previous(&path)?.bytes.unwrap(), b"hello");
        Ok(())
    }
    #[test]
    fn unchanged_routing_repairs_missing_and_truncated_packs() -> Result<()> {
        let store = memory();
        let dir = tempfile::tempdir()?;
        fs::create_dir(dir.path().join("authority"))?;
        let key = "authority/0000.0123456789abcdef01234567.bin.gz";
        fs::write(dir.path().join(key), b"correct")?;
        let sync = || store.upload_files(dir.path(), "authority", &[key.to_owned()]);
        sync()?;
        store.send(key, b"short".to_vec())?;
        sync()?;
        assert_eq!(store.previous(key)?.bytes.unwrap(), b"correct");
        store.rt.block_on(store.backend.delete(&store.key(key)?))?;
        sync()?;
        assert_eq!(store.previous(key)?.bytes.unwrap(), b"correct");
        Ok(())
    }
    #[test]
    fn root_rollback_after_stale_etag() {
        let s = memory();
        for k in ["manifest.json", "manifest.min.json"] {
            s.send(k, b"old".to_vec()).unwrap();
        }
        let before = (
            s.previous("manifest.json").unwrap(),
            s.previous("manifest.min.json").unwrap(),
        );
        s.send("manifest.min.json", b"newer".to_vec()).unwrap();
        assert!(s.root(b"new".to_vec(), before).is_err());
        assert_eq!(s.previous("manifest.json").unwrap().bytes.unwrap(), b"old");
        assert_eq!(
            s.previous("manifest.min.json").unwrap().bytes.unwrap(),
            b"newer"
        );
    }
    #[test]
    fn reject_traversal_and_lost_coverage() {
        let s = memory();
        assert!(s.key("a/../b").is_err());
        s.send("root", br#"{"shards":[{"id":"quebec"}]}"#.to_vec())
            .unwrap();
        assert!(s
            .verify_coverage(&s.previous("root").unwrap(), &["ontario".to_owned()])
            .is_err());
    }
}

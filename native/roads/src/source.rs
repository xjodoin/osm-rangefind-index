//! Decode OSM blocks in source order. For multi-profile runs retain only
//! potential roads, their referenced nodes and routing relations in a
//! private temporary file. One graph at a time consumes this shared input.
use crate::{encode::Binary, extract::Point, profile::*};
use anyhow::{bail, ensure, Context, Result};
use libdeflater::{CompressionLvl, Compressor, Decompressor};
use osmpbf::{BlobReader, BlobType, PrimitiveBlock, RelMemberType};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};
// Decompress small batches on independent threads. Iterate the decoded
// blocks in source order so turn tie-breaking and dictionary ids do not
// change with thread scheduling. Pass two skips all way-only blocks.
fn scan(
    path: &Path,
    pool: &rayon::ThreadPool,
    keep: impl Fn(usize) -> bool,
    mut visit: impl FnMut(usize, PrimitiveBlock) -> Result<()>,
) -> Result<()> {
    use rayon::prelude::*;
    let mut reader = BlobReader::from_path(path)?.enumerate();
    let (_, header) = reader
        .next()
        .ok_or_else(|| anyhow::anyhow!("Missing PBF header"))?;
    let header = header?;
    ensure!(
        matches!(header.get_type(), BlobType::OsmHeader),
        "Invalid PBF header"
    );
    header.to_headerblock()?;
    let mut data_seen = false;
    loop {
        let mut batch = Vec::new();
        for (i, b) in reader.by_ref() {
            let b = b?;
            if !matches!(b.get_type(), BlobType::OsmData) {
                continue;
            }
            data_seen = true;
            if keep(i) {
                batch.push((i, b));
                if batch.len() == pool.current_num_threads() * 2 {
                    break;
                }
            }
        }
        if batch.is_empty() {
            break;
        }
        let blocks: Vec<_> = pool.install(|| {
            batch
                .par_iter()
                .map(|(i, b)| (*i, b.to_primitiveblock()))
                .collect()
        });
        drop(batch);
        for (i, block) in blocks {
            visit(i, block?)?
        }
    }
    ensure!(data_seen, "No PBF data blocks");
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    Way,
    Route,
    Turn,
}

pub(crate) enum Reader<'a> {
    Pbf {
        path: &'a Path,
        pool: rayon::ThreadPool,
        node_blocks: Vec<usize>,
    },
    Cached(&'a mut Cache),
}

type WayVisitor<'a> = dyn FnMut(Kind, i64, &[i64], &Tags) -> Result<()> + 'a;
type NodeVisitor<'a> = dyn FnMut(i64, Point, Option<&Tags>) -> Result<()> + 'a;
impl<'a> Reader<'a> {
    fn open(path: &'a Path) -> Result<Self> {
        let workers = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(4);
        Ok(Self::Pbf {
            path,
            pool: rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()?,
            node_blocks: vec![],
        })
    }

    pub(crate) fn ways(
        &mut self,
        mut visit: impl FnMut(Kind, i64, &[i64], &Tags) -> Result<()>,
    ) -> Result<()> {
        let (path, pool, node_blocks) = match self {
            Self::Cached(cache) => return cache.read_ways(&mut visit),
            Self::Pbf {
                path,
                pool,
                node_blocks,
            } => (*path, pool, node_blocks),
        };
        let mut links = vec![];
        scan(
            path,
            pool,
            |_| true,
            |i, block| {
                if block.groups().any(|group| {
                    group.nodes().next().is_some() || group.dense_nodes().next().is_some()
                }) {
                    node_blocks.push(i)
                }
                for group in block.groups() {
                    for way in group.ways() {
                        if !way.tags().any(|(k, v)| {
                            k == "highway"
                                || (k == "route"
                                    && matches!(v, "ferry" | "shuttle" | "shuttle_train"))
                        }) {
                            continue;
                        }
                        links.clear();
                        links.extend(way.refs());
                        visit(Kind::Way, way.id(), &links, &way.tags().collect())?;
                    }
                    for rel in group.relations() {
                        let t: Tags = rel.tags().collect();
                        let ty = get(&t, "type");
                        links.clear();
                        if ty == "route"
                            && matches!(get(&t, "route"), "road" | "hgv")
                            && !get(&t, "ref").is_empty()
                        {
                            links.extend(
                                rel.members()
                                    .filter(|m| m.member_type == RelMemberType::Way)
                                    .map(|m| m.member_id),
                            );
                            visit(Kind::Route, 0, &links, &t)?;
                        } else if matches!(ty, "connectivity" | "destination_sign" | "restriction")
                        {
                            // Fixed from/to/via-node columns followed by the
                            // ordered via-way chain, if one is present.
                            links.resize(3, 0);
                            for m in rel.members() {
                                match (&m.member_type, m.role()?) {
                                    (RelMemberType::Way, "from") => links[0] = m.member_id,
                                    (RelMemberType::Way, "to") => links[1] = m.member_id,
                                    (RelMemberType::Node, "via") => links[2] = m.member_id,
                                    (RelMemberType::Node, "intersection")
                                        if ty == "destination_sign" =>
                                    {
                                        links[2] = m.member_id
                                    }
                                    (RelMemberType::Way, "via") if ty == "restriction" => {
                                        links.push(m.member_id)
                                    }
                                    _ => (),
                                }
                            }
                            visit(Kind::Turn, 0, &links, &t)?;
                        }
                    }
                }
                Ok(())
            },
        )
    }
    pub(crate) fn nodes(
        &mut self,
        mut visit: impl FnMut(i64, Point, Option<&Tags>) -> Result<()>,
        ids: &[i64],
    ) -> Result<()> {
        let (path, pool, node_blocks) = match self {
            Self::Cached(cache) => return cache.read_nodes(&mut visit),
            Self::Pbf {
                path,
                pool,
                node_blocks,
            } => (*path, pool, node_blocks),
        };
        let mut cursor = 0;
        let mut previous = i64::MIN;
        let mut emit = |id: i64,
                        lat: i64,
                        lon: i64,
                        tags: &mut dyn Iterator<Item = (&str, &str)>|
         -> Result<()> {
            if id < previous {
                cursor = ids.partition_point(|&v| v < id);
            }
            previous = id;
            while cursor < ids.len() && ids[cursor] < id {
                cursor += 1;
            }
            if ids.get(cursor) != Some(&id) {
                return Ok(());
            }
            let point = [
                (lat + 50).div_euclid(100) as i32,
                (lon + 50).div_euclid(100) as i32,
            ];
            let t: Tags = tags.collect();
            visit(id, point, (!t.is_empty()).then_some(&t))
        };
        scan(
            path,
            pool,
            |i| node_blocks.binary_search(&i).is_ok(),
            |_, block| {
                for group in block.groups() {
                    for n in group.dense_nodes() {
                        emit(n.id(), n.nano_lat(), n.nano_lon(), &mut n.tags())?
                    }
                    for n in group.nodes() {
                        emit(n.id(), n.nano_lat(), n.nano_lon(), &mut n.tags())?
                    }
                }
                Ok(())
            },
        )
    }
}

// Separate bounded members permit streaming replay with a fixed working
// set. The in-memory offsets are private to this process. A failed worker
// never leaves a named cache for a later region to accidentally reuse.
const FRAME: usize = 1 << 20;
struct Frame {
    logical: usize,
    compressed: usize,
}
struct Writer {
    data: Vec<u8>,
    output: Vec<u8>,
    codec: Compressor,
}
impl Writer {
    fn tags(&mut self, t: &Tags) {
        self.data.v(t.len());
        for (k, v) in t {
            self.data.string(k);
            self.data.string(v);
        }
    }
    fn flush(&mut self, file: &mut File, index: &mut Vec<Frame>) -> Result<()> {
        if self.data.is_empty() {
            return Ok(());
        }
        let logical = self.data.len();
        self.output
            .resize(self.codec.gzip_compress_bound(logical), 0);
        let compressed = self
            .codec
            .gzip_compress(&self.data, &mut self.output)
            .map_err(|e| anyhow::anyhow!("Compressing shared road data: {e}"))?;
        file.write_all(&self.output[..compressed])?;
        index.push(Frame {
            logical,
            compressed,
        });
        self.data.clear();
        Ok(())
    }
}
pub(crate) struct Cursor<'a>(pub(crate) &'a [u8]);
impl<'a> Cursor<'a> {
    pub(crate) fn v(&mut self) -> Result<u64> {
        let mut val = 0;
        for shift in (0..=63).step_by(7) {
            let (&b, tail) = self.0.split_first().context("Truncated road cache")?;
            self.0 = tail;
            val |= u64::from(b & 127) << shift;
            if b < 128 {
                return Ok(val);
            }
        }
        bail!("Invalid road cache integer")
    }
    fn z(&mut self) -> Result<i64> {
        let v = self.v()?;
        Ok((v >> 1) as i64 ^ -((v & 1) as i64))
    }
    fn string(&mut self) -> Result<&'a str> {
        let len = usize::try_from(self.v()?)?;
        let (bytes, tail) = self
            .0
            .split_at_checked(len)
            .context("Truncated road cache string")?;
        self.0 = tail;
        Ok(std::str::from_utf8(bytes)?)
    }
    fn tags(&mut self) -> Result<Tags<'a>> {
        let len = self.v()?;
        ensure!(len <= self.0.len() as u64 / 2, "Invalid road cache tags");
        let mut t = Tags::with_capacity(len as usize);
        for _ in 0..len {
            t.insert(self.string()?, self.string()?);
        }
        Ok(t)
    }
}
fn replay(
    file: &mut File,
    frames: &[Frame],
    mut visit: impl FnMut(&mut Cursor) -> Result<()>,
) -> Result<()> {
    let mut bytes = vec![];
    let mut raw = vec![];
    let mut codec = Decompressor::new();
    for frame in frames {
        bytes.resize(frame.compressed, 0);
        raw.resize(frame.logical, 0);
        file.read_exact(&mut bytes)?;
        let len = codec
            .gzip_decompress(&bytes, &mut raw)
            .map_err(|e| anyhow::anyhow!("Reading shared road data: {e}"))?;
        ensure!(len == frame.logical, "Truncated shared road data");
        let mut cursor = Cursor(&raw);
        while !cursor.0.is_empty() {
            visit(&mut cursor)?;
        }
    }
    Ok(())
}

pub(crate) struct Cache {
    file: File,
    ways: Vec<Frame>,
    nodes: Vec<Frame>,
    nodes_offset: u64,
    bytes: u64,
}
impl Cache {
    fn prepare(path: &Path, dir: &Path) -> Result<Self> {
        let mut source = Reader::open(path)?;
        let mut file = tempfile::tempfile_in(dir)?;
        let mut writer = Writer {
            data: Vec::with_capacity(FRAME),
            output: vec![],
            codec: Compressor::new(CompressionLvl::new(1).unwrap()),
        };
        let mut ways = vec![];
        let mut ids = vec![];
        source.ways(|kind, id, links, t| {
            if kind == Kind::Way {
                ids.extend_from_slice(links);
            }
            writer.data.push(kind as u8);
            writer.data.z(id);
            writer.data.v(links.len());
            let mut prev = 0;
            for &link in links {
                writer.data.z(link.wrapping_sub(prev));
                prev = link;
            }
            writer.tags(t);
            if writer.data.len() >= FRAME {
                writer.flush(&mut file, &mut ways)?;
            }
            Ok(())
        })?;
        writer.flush(&mut file, &mut ways)?;
        let nodes_offset = file.stream_position()?;
        ids.sort_unstable();
        ids.dedup();
        let mut nodes = vec![];
        let mut last_id = 0;
        let mut last = [0, 0];
        source.nodes(
            |id, p, t| {
                writer.data.z(id.wrapping_sub(last_id));
                last_id = id;
                writer.data.point_delta(p, last);
                last = p;
                if let Some(t) = t {
                    writer.tags(t)
                } else {
                    writer.data.push(0);
                }
                if writer.data.len() >= FRAME {
                    writer.flush(&mut file, &mut nodes)?;
                }
                Ok(())
            },
            &ids,
        )?;
        writer.flush(&mut file, &mut nodes)?;
        let bytes = file.stream_position()?;
        Ok(Self {
            file,
            ways,
            nodes,
            nodes_offset,
            bytes,
        })
    }
    fn read_ways(&mut self, visit: &mut WayVisitor) -> Result<()> {
        self.file.rewind()?;
        let mut links = Vec::new();
        replay(&mut self.file, &self.ways, |c| {
            let kind = match c.v()? {
                0 => Kind::Way,
                1 => Kind::Route,
                2 => Kind::Turn,
                _ => bail!("Invalid road record"),
            };
            let id = c.z()?;
            let count = c.v()?;
            ensure!(kind != Kind::Turn || count >= 3, "Invalid road relation");
            links.clear();
            let mut prev = 0i64;
            for _ in 0..count {
                prev = prev.wrapping_add(c.z()?);
                links.push(prev);
            }
            visit(kind, id, &links, &c.tags()?)
        })
    }
    fn read_nodes(&mut self, visit: &mut NodeVisitor) -> Result<()> {
        self.file.seek(SeekFrom::Start(self.nodes_offset))?;
        let mut id = 0i64;
        let mut point = [0i32; 2];
        replay(&mut self.file, &self.nodes, |c| {
            id = id.wrapping_add(c.z()?);
            for v in &mut point {
                *v = i32::try_from(*v as i64 + c.z()?)?;
            }
            if let Some((&0, tail)) = c.0.split_first() {
                c.0 = tail;
                visit(id, point, None)
            } else {
                visit(id, point, Some(&c.tags()?))
            }
        })
    }
}

/// Per-region input. Keep it alive across profiles and stage each output
/// separately. The temporary file is released on drop, even after an error.
pub struct Source {
    path: PathBuf,
    scratch: PathBuf,
    share: bool,
    cache: Option<Cache>,
    identity: Option<(u64, SystemTime)>,
    reuse: bool,
    stats: crate::PartitionStats,
}
impl Source {
    /// The first build prepares the shared input for two or more pending
    /// profiles. A single pending profile reads the original PBF directly.
    pub fn new(pbf: &Path, scratch: &Path, pending: usize) -> Result<Self> {
        Ok(Self {
            path: pbf.to_owned(),
            scratch: scratch.to_owned(),
            share: pending > 1,
            cache: None,
            identity: None,
            reuse: false,
            stats: Default::default(),
        })
    }
    /// Keep a bounded private contraction cache per profile in the scratch
    /// directory. The directory must survive publication and stay outside
    /// the public output tree.
    pub fn with_partition_cache(mut self) -> Self {
        self.reuse = true;
        self
    }
    /// Cache results for the last successfully built profile.
    pub fn partition_stats(&self) -> crate::PartitionStats {
        self.stats
    }
    /// Actual temporary bytes retained between profiles.
    pub fn scratch_bytes(&self) -> u64 {
        self.cache.as_ref().map_or(0, |c| c.bytes)
    }
    fn stamp(&self) -> Result<(u64, SystemTime)> {
        let m = self.path.metadata()?;
        Ok((m.len(), m.modified()?))
    }
    /// Write one profile. A caller may checkpoint and publish immediately.
    pub fn build(
        &mut self,
        output: &Path,
        mode: &str,
        config: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let (graph, bytes) = self.graph(mode, config)?;
        let mut reuse = if self.reuse {
            std::fs::create_dir_all(output)?;
            let public = output.canonicalize()?;
            self.scratch
                .canonicalize()
                .ok()
                .filter(|dir| !dir.starts_with(&public))
                .map(|dir| crate::overlay::PartitionCache::open(&dir, mode, bytes))
        } else {
            None
        };
        let manifest = crate::encode::write(output, graph, mode, config, bytes, reuse.as_mut())?;
        if let Some(cache) = reuse {
            self.stats = cache.finish();
        }
        Ok(manifest)
    }
    pub(crate) fn graph(
        &mut self,
        mode: &str,
        config: &serde_json::Value,
    ) -> Result<(crate::extract::Graph, u64)> {
        ensure!(
            matches!(mode, "car" | "bike" | "foot"),
            "Unknown road profile {mode}"
        );
        self.stats = Default::default();
        let stamp = self.stamp()?;
        ensure!(
            self.identity.is_none_or(|id| id == stamp),
            "Input PBF changed between road profiles"
        );
        if self.share && self.cache.is_none() {
            let cache = Cache::prepare(&self.path, &self.scratch)?;
            ensure!(
                self.stamp()? == stamp,
                "Input PBF changed during shared road preparation"
            );
            self.cache = Some(cache);
        }
        self.identity = Some(stamp);
        let mut reader = match self.cache.as_mut() {
            Some(cache) => Reader::Cached(cache),
            None => Reader::open(&self.path)?,
        };
        let graph = crate::extract::extract(&mut reader, mode, config)?;
        drop(reader);
        ensure!(
            self.stamp()? == stamp,
            "Input PBF changed during extraction"
        );
        if graph.nodes.len() < 2 || graph.edges.is_empty() {
            return Err(crate::NoNetwork.into());
        }
        Ok((graph, stamp.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    // Raw PBF with one way and two ordinary (non-dense) nodes. Keep the
    // fixture independent of external downloads and JS tooling.
    fn sample(highway: &[u8]) -> Vec<u8> {
        fn field(n: u8, value: &[u8]) -> Vec<u8> {
            assert!(value.len() < 128);
            [&[n * 8 + 2, value.len() as u8][..], value].concat()
        }
        fn blob(kind: &[u8], raw: &[u8]) -> Vec<u8> {
            let body = field(1, raw);
            let mut header = field(1, kind);
            header.extend([24, body.len() as u8]);
            let mut out = (header.len() as u32).to_be_bytes().to_vec();
            out.extend(header);
            out.extend(body);
            out
        }
        let strings = [field(1, b""), field(1, b"highway"), field(1, highway)].concat();
        let group = [
            field(1, &[8, 2, 64, 0, 72, 0]),
            field(1, &[8, 4, 64, 0, 72, 100]),
            field(3, &[8, 5, 18, 1, 1, 26, 1, 2, 66, 2, 2, 2]),
        ]
        .concat();
        let data = [field(1, &strings), field(2, &group)].concat();
        [
            blob(b"OSMHeader", &field(4, b"OsmSchema-V0.6")),
            blob(b"OSMData", &data),
        ]
        .concat()
    }

    #[test]
    fn shared_profiles_match_direct_builds_and_release_spool() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let scratch = dir.path().join("private");
        fs::create_dir(&scratch)?;
        let path = dir.path().join("input");
        fs::write(&path, sample(b"residential"))?;
        let mut source = Source::new(&path, &scratch, 3)?;
        assert_eq!(source.scratch_bytes(), 0);
        let config = json!({"portalRegions":[{"id":"q","bbox":[-1,-1,1,1]}]});
        for mode in ["bike", "foot", "car"] {
            let cached = source.build(&dir.path().join(mode), mode, &config)?;
            let direct = crate::build(
                &path,
                &dir.path().join(format!("{mode}-direct")),
                mode,
                &config,
            )?;
            assert_eq!(cached, direct);
            assert_eq!(cached["portalCandidates"], 2);
            assert!(source.scratch_bytes() > 0);
        }
        drop(source);
        assert_eq!(fs::read_dir(&scratch)?.count(), 0);
        Ok(())
    }

    #[test]
    fn joint_manifest_is_last_and_compact_layout_is_reproducible() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("input");
        fs::write(&path, sample(b"residential"))?;
        let direct = crate::build(&path, &dir.path().join("direct"), "car", &json!({}))?;
        for (name, config) in [
            ("compact", json!({})),
            ("masked", json!({"sharedCuts":true})),
            ("all", json!({"shareCar":true})),
        ] {
            let out = dir.path().join(name);
            let manifest = crate::build_shared(&path, &out, &config)?;
            let published: serde_json::Value =
                serde_json::from_slice(&fs::read(out.join("manifest.json"))?)?;
            assert_eq!(manifest, published);
            if name == "masked" {
                assert_eq!(manifest["profiles"]["car"], direct);
            }
            if name == "compact" {
                let mut expected = direct.clone();
                let car = &manifest["profiles"]["car"];
                let mut source = Source::new(&path, dir.path(), 3)?.with_partition_cache();
                for mode in crate::shared::MODES {
                    let single = source.build(
                        &dir.path().join(format!("single-{mode}")),
                        mode,
                        &json!({"compact":true}),
                    )?;
                    assert_eq!(single, manifest["profiles"][mode]);
                }
                assert_ne!(car["root"], direct["root"]);
                expected["root"] = car["root"].clone();
                assert_eq!(car, &expected);
                let repeated = crate::build_shared(&path, &dir.path().join("repeat"), &config)?;
                assert_eq!(manifest, repeated);
            }
            for mode in crate::shared::MODES {
                let profile = &manifest["profiles"][mode];
                assert_eq!(profile["profile"], mode);
                assert!(out.join(profile["root"].as_str().unwrap()).is_file());
            }
            assert!(crate::build_shared(&path, &out, &json!({})).is_err());
        }
        let out = dir.path().join("missing");
        fs::write(&path, sample(b"footway"))?;
        assert!(crate::build_shared(&path, &out, &json!({})).is_err());
        assert!(!out.join("manifest.json").exists());
        Ok(())
    }

    #[test]
    fn unavailable_profile_does_not_discard_shared_input() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("input");
        fs::write(&path, sample(b"footway"))?;
        let mut source = Source::new(&path, dir.path(), 2)?;
        let result = source.build(&dir.path().join("car"), "car", &json!({}));
        assert!(result.unwrap_err().is::<crate::NoNetwork>());
        assert_eq!(
            source.build(&dir.path().join("foot"), "foot", &json!({}))?["nodes"],
            2
        );
        fs::write(&path, sample(b"residential"))?;
        assert!(source
            .build(&dir.path().join("other"), "foot", &json!({}))
            .unwrap_err()
            .to_string()
            .contains("changed"));
        Ok(())
    }

    #[test]
    fn single_pending_profile_requires_no_temporary_storage() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("input");
        fs::write(&path, sample(b"residential"))?;
        let mut source = Source::new(&path, &dir.path().join("missing"), 1)?;
        source.build(&dir.path().join("car"), "car", &json!({}))?;
        assert_eq!(source.scratch_bytes(), 0);
        Ok(())
    }

    #[test]
    fn incomplete_spool_fails_the_profile_without_publishing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("input");
        fs::write(&path, sample(b"residential"))?;
        let mut source = Source::new(&path, dir.path(), 2)?;
        let car = dir.path().join("car");
        source.build(&car, "car", &json!({}))?;
        let cache = source.cache.as_mut().unwrap();
        cache.file.set_len(cache.bytes - 1)?;
        let bike = dir.path().join("bike");
        assert!(source.build(&bike, "bike", &json!({})).is_err());
        assert!(!bike.exists());
        assert!(car.join("manifest.json").exists());
        Ok(())
    }
}

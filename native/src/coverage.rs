//! Reconstruct conservative shard bounds from verified, immutable point routes.
use anyhow::{ensure, Context, Result};

use flate2::read::GzDecoder;
use rangefind::codec::directory::{parse_directory_page, parse_directory_root};
use rangefind::geo::cells::decode_geo_cell_block;
use rangefind::pointer::Pointer;
use reqwest::blocking::Client;
use rf_search::coverage::Coverage;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
    time::Duration,
};

fn field(v: &Value) -> Result<&str> {
    v.as_str().context("missing string in manifest")
}

fn digest(name: &str) -> Result<&str> {
    name.split('.')
        .find(|s| s.len() == 24 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("expected content-addressed object")
}

fn verify(bytes: &[u8], hash: &str) -> Result<()> {
    ensure!(
        matches!(hash.len(), 24 | 64) && hex::encode(Sha256::digest(bytes)).starts_with(hash),
        "object hash mismatch"
    );
    Ok(())
}

fn unpack(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut raw = vec![];
    GzDecoder::new(bytes)
        .take(64 * 1024 * 1024 + 1)
        .read_to_end(&mut raw)?;
    ensure!(raw.len() <= 64 * 1024 * 1024, "oversize gzip member");
    Ok(raw)
}

struct Origin<'a> {
    base: &'a str,
    client: Client,
}
impl Origin<'_> {
    fn get(&self, key: &str, range: Option<(u64, u64)>) -> Result<Vec<u8>> {
        ensure!(
            key.split('/').all(|s| !matches!(s, "" | "." | "..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))),
            "invalid key {key}"
        );
        let cap = range.map_or(16 << 20, |(_, n)| n);
        ensure!((1..=128 << 20).contains(&cap), "invalid object size");
        let mut data = vec![];
        if self.base.starts_with("https://") {
            let mut req = self
                .client
                .get(format!("{}/{key}", self.base.trim_end_matches('/')))
                .header("Accept-Encoding", "identity");
            if let Some((start, n)) = range {
                req = req.header("Range", format!("bytes={start}-{}", start + n - 1));
            }
            let resp = req.send()?.error_for_status()?;
            ensure!(
                resp.status().as_u16() == if range.is_some() { 206 } else { 200 },
                "unexpected HTTP status for {key}"
            );
            resp.take(cap + 1).read_to_end(&mut data)?;
        } else {
            let mut f = File::open(Path::new(self.base).join(key))
                .with_context(|| format!("opening {key}"))?;
            if let Some((start, _)) = range {
                f.seek(SeekFrom::Start(start))?;
            }
            f.take(cap + u64::from(range.is_none()))
                .read_to_end(&mut data)?;
        }
        ensure!(
            data.len() as u64 <= cap && (range.is_none() || data.len() as u64 == cap),
            "unexpected length for {key}"
        );
        Ok(data)
    }

    fn object(&self, key: &str) -> Result<Vec<u8>> {
        let hash = digest(key.rsplit('/').next().unwrap())?;
        let data = self.get(key, None)?;
        verify(&data, hash)?;
        Ok(data)
    }
}

// Mercator clamps polar points into the first and last rows. Expand
// the inverse projection by one coordinate unit for floating point noise.
fn tile(y: u32, x: u32) -> [i32; 4] {
    let lat = |y: u32| {
        (std::f64::consts::PI * (1. - y as f64 / 16384.))
            .sinh()
            .atan()
            .to_degrees()
            * 1e7
    };
    let lon = |x: u32| (x as f64 / 32768. * 360. - 180.) * 1e7;
    [
        if y == 32767 {
            -900_000_000
        } else {
            lat(y + 1).floor() as i32 - 1
        },
        (lon(x).floor() as i32 - 1).max(-1_800_000_000),
        if y == 0 {
            900_000_000
        } else {
            lat(y).ceil() as i32 + 1
        },
        (lon(x + 1).ceil() as i32 + 1).min(1_800_000_000),
    ]
}

struct Cells {
    seen: roaring::RoaringBitmap,
    count: u64,
    leaf_size: usize,
    cover: Coverage,
}
impl Cells {
    fn add(&mut self, key: &str, raw: &[u8]) -> Result<()> {
        let block = decode_geo_cell_block(raw).map_err(|e| anyhow::anyhow!(e.to_string()))?;
        ensure!(
            block.block_zoom == 9
                && key
                    == format!(
                        "location|type|000000|09|{:07}|{:07}",
                        block.block_y, block.block_x
                    ),
            "wrong cell block"
        );
        for route in block.routes {
            let Some(coord) = route
                .key
                .strip_prefix("15:")
                .and_then(|s| s.strip_suffix(":0"))
            else {
                continue;
            };
            let (y, x) = coord.split_once(':').context("bad cell key")?;
            let (y, x) = (y.parse::<u32>()?, x.parse::<u32>()?);
            ensure!(
                y < 32768
                    && x < 32768
                    && u64::from(y >> 6) == block.block_y
                    && u64::from(x >> 6) == block.block_x,
                "invalid cell"
            );
            self.cover.include(tile(y, x));
            for member in route.members {
                for ord in member.ordinals {
                    ensure!(ord < self.leaf_size as u64, "invalid ordinal");
                    let position = (member.leaf as usize)
                        .checked_mul(self.leaf_size)
                        .and_then(|pos| pos.checked_add(ord as usize))
                        .context("ordinal overflow")?;
                    ensure!((position as u64) < self.count, "invalid point");
                    ensure!(self.seen.insert(position as u32), "duplicate point");
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Value> {
        ensure!(self.seen.len() == self.count, "incomplete geo coverage");
        Ok(json!(self.cover.finish()))
    }
}

fn repair(source: &Origin, shard: &Value) -> Result<Value> {
    let base = field(&shard["path"])?;
    let name = field(&shard["manifest"])?;
    let manifest: Value = serde_json::from_slice(&source.object(&format!("{base}{name}"))?)?;
    ensure!(
        manifest["generations"].is_null() && manifest["total"] == shard["total"],
        "unsupported or stale shard"
    );
    let geo = &manifest["geo"]["fields"]["location"];
    let count = geo["total"].as_u64().context("missing point count")?;
    let size = geo["leaf_size"].as_u64().context("missing leaf size")?;
    ensure!(
        (1..=500_000_000).contains(&count) && (1..=8192).contains(&size),
        "invalid geo size"
    );
    let mut cells = Cells {
        seen: Default::default(),
        count,
        leaf_size: size as usize,
        cover: Coverage::default(),
    };
    let index = &geo["category_cells"][0];
    ensure!(
        index["format"] == "rfgeocategorycell-v1"
            && index["all_code"] == 0
            && index["block_zoom"] == 9
            && index["field"] == "location"
            && index["facet"] == "type",
        "no all-points cell index"
    );
    let dir = &index["directory"];
    let table: Vec<String> = serde_json::from_value(dir["pack_table"].clone())?;
    let data = source.object(&format!("{}{}", base, field(&dir["root"])?))?;
    verify(&data, field(&dir["root_hash"])?)?;
    let root = parse_directory_root(&unpack(&data)?).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let mut packs: BTreeMap<String, Vec<(String, Pointer)>> = BTreeMap::new();
    let prefix = "location|type|000000|";
    for page in root.pages {
        if !page.first.starts_with(prefix) {
            continue;
        }
        let data = source.object(&format!("{}{}{}", base, field(&dir["pages"])?, page.file))?;
        let page_data = parse_directory_page(&unpack(&data)?, &table)
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        ensure!(
            page.count == page_data.entries.len(),
            "invalid directory page"
        );
        for (key, p) in page_data.entries {
            if key.starts_with(prefix) {
                packs.entry(p.pack.to_string()).or_default().push((key, p));
            }
        }
    }
    for (pack, entries) in packs {
        let path = format!("{}{}/{}", base, field(&index["pack_dir"])?, pack);
        let start = entries[0].1.offset;
        let last = &entries.last().unwrap().1;
        let length = last
            .offset
            .checked_add(last.length)
            .and_then(|end| end.checked_sub(start))
            .context("invalid pack span")?;
        let data = source.get(&path, Some((start, length)))?;
        for (key, p) in entries {
            let a = p.offset.checked_sub(start).context("unordered pack")?;
            let b = a.checked_add(p.length).context("bad pack size")?;
            let bytes = data.get(a as usize..b as usize).context("truncated pack")?;
            let sum = p.checksum.context("missing checksum")?;
            ensure!(
                sum.algorithm.as_ref() == "sha256" && sum.value.len() == 64,
                "invalid checksum"
            );
            verify(bytes, &sum.value)?;
            cells.add(&key, &unpack(bytes)?)?;
        }
    }
    cells.finish()
}

pub fn update(root: &mut Value, base: &str, regions: Vec<String>) -> Result<()> {
    let source = Origin {
        base,
        client: Client::builder()
            .timeout(Duration::from_secs(90))
            .redirect(reqwest::redirect::Policy::none())
            .build()?,
    };
    ensure!(
        root["format"] == "rangefind-sharded-v1",
        "not a sharded manifest"
    );
    let mut requested: BTreeSet<_> = regions.into_iter().collect();
    for shard in root["shards"].as_array_mut().context("missing shards")? {
        let id = field(&shard["id"])?.to_owned();
        if requested.remove(&id) {
            let boxes = repair(&source, shard).with_context(|| format!("repairing {id}"))?;
            eprintln!("{id} {boxes}");
            shard["geo_coverage"] = boxes;
        }
    }
    ensure!(requested.is_empty(), "missing regions {requested:?}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rf_search::binary::Encode;

    fn empty() -> Cells {
        Cells {
            seen: Default::default(),
            count: 2,
            leaf_size: 2,
            cover: Coverage::default(),
        }
    }

    fn block(ord: usize) -> Vec<u8> {
        let mut raw = b"RFGC".to_vec();
        raw.seq(&[1, 9, 0, 0, 1, 15, 0, 0, 0, 1, 0, 1, ord]);
        raw
    }

    #[test]
    fn requires_each_ordinal_once_and_correct_block() -> Result<()> {
        let key = "location|type|000000|09|0000000|0000000";
        assert!(empty().add("wrong", &block(0)).is_err());
        assert!(empty().add(key, &block(2)).is_err());
        let mut missing = empty();
        missing.add(key, &block(0))?;
        assert!(missing.add(key, &block(0)).is_err());
        assert!(missing.finish().is_err());
        let mut valid = empty();
        valid.add(key, &block(0))?;
        valid.add(key, &block(1))?;
        assert_eq!(valid.finish()?[0][2], 90.0);
        Ok(())
    }

    #[test]
    fn inverse_tile_covers_e7_rounding_poles_and_date_line() {
        use rangefind::geo::cells::geo_cell_for_e7;
        for lat in [
            -900000000, -850511288, -450000000, -1, 0, 1, 450000000, 850511288, 900000000,
        ] {
            for lon in [-1800000000, -734985351, -1, 0, 1, 1799999999, 1800000000] {
                let t = geo_cell_for_e7(lat as f64, lon as f64, 15.);
                let [s, w, n, e] = tile(t.y, t.x);
                assert!(s <= lat && lat <= n && w <= lon && lon <= e);
            }
        }
    }

    #[test]
    fn refuses_unpinned_or_damaged_objects() {
        assert!(digest("manifest.min.json").is_err());
        assert!(verify(b"corrupt", &hex::encode(Sha256::digest(b"original"))).is_err());
    }
}

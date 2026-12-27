//! Content-addressed pack and directory writers for the Rangefind wire format.
#[path = "../../pack_boundary.rs"]
mod pack_boundary;
use anyhow::{ensure, Result};
use libdeflater::{CompressionLvl, Compressor};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};

pub trait Encode {
    fn var(&mut self, n: usize);
    fn seq(&mut self, ns: &[usize]) {
        for &n in ns {
            self.var(n);
        }
    }
    fn text(&mut self, s: &str);
    fn zig(&mut self, n: i32) {
        self.var(((n << 1) ^ (n >> 31)) as u32 as usize);
    }
}
impl Encode for Vec<u8> {
    fn var(&mut self, mut n: usize) {
        while n >= 128 {
            self.push((n as u8) | 128);
            n >>= 7;
        }
        self.push(n as u8)
    }
    fn text(&mut self, s: &str) {
        self.var(s.len());
        self.extend(s.as_bytes());
    }
}
/// Rangefind front coding counts UTF-16 units but stores the suffix as
/// UTF-8, so split only between complete Unicode scalars.
pub fn front(b: &mut Vec<u8>, last: &str, key: &str) {
    let mut bytes = 0;
    let mut units = 0;
    for (l, r) in last.chars().zip(key.chars()) {
        if l != r {
            break;
        }
        bytes += l.len_utf8();
        units += l.len_utf16();
    }
    b.var(units);
    b.text(&key[bytes..]);
}
pub fn compressed(buf: &[u8]) -> Vec<u8> {
    compress_member(buf, false)
}
fn compress_member(buf: &[u8], small_doc: bool) -> Vec<u8> {
    thread_local! {
        static ZIP: std::cell::RefCell<Compressor> = std::cell::RefCell::new(Compressor::new(CompressionLvl::new(6).unwrap()));
        static FAST: std::cell::RefCell<Compressor> = std::cell::RefCell::new(Compressor::new(CompressionLvl::new(1).unwrap()));
    }
    let compressor = if small_doc { &FAST } else { &ZIP };
    compressor.with(|enc| {
        let mut enc = enc.borrow_mut();
        let mut out = vec![0; enc.gzip_compress_bound(buf.len())];
        let n = enc.gzip_compress(buf, &mut out).expect("compress bound");
        out.truncate(n);
        out
    })
}
pub fn object(base: &Path, name: &str, b: &[u8]) -> Result<(String, String, usize)> {
    let data = compressed(b);
    let digest = hex::encode(Sha256::digest(&data));
    let file = format!("{name}.{}.bin.gz", &digest[..24]);
    let path = base.join(&file);
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, &data)?;
    Ok((file, digest, data.len()))
}
pub(crate) const DEFAULT_PACK_LIMIT: usize = 128 * 1024 * 1024;
pub struct Packs {
    dir: PathBuf,
    limit: usize,
    content_defined: bool,
    used: usize,
    hash: Sha256,
    current: Option<BufWriter<File>>,
    table: Vec<String>,
}
#[derive(Debug, Clone)]
pub struct Ptr {
    pub pack: usize,
    pub start: usize,
    pub len: usize,
    pub raw: usize,
    pub hash: [u8; 32],
    pub xxh3: u64,
}
impl Ptr {
    pub fn encode(&self, b: &mut Vec<u8>, physical: bool) {
        b.seq(&[self.pack, self.start, self.len]);
        if physical {
            b.var(self.len)
        }
        b.var(self.raw);
        b.text("sha256");
        b.text(&hex::encode(self.hash))
    }
}
impl Packs {
    pub fn new(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            limit: DEFAULT_PACK_LIMIT,
            content_defined: false,
            used: 0,
            hash: Sha256::new(),
            current: None,
            table: Vec::new(),
        })
    }
    pub(crate) fn content_defined(mut self, enabled: bool) -> Self {
        if enabled {
            self.limit = 2 * 1024 * 1024;
            self.content_defined = true;
        }
        self
    }
    fn flush(&mut self) -> Result<()> {
        if let Some(mut writer) = self.current.take() {
            writer.flush()?;
            drop(writer);
            let digest = hex::encode(self.hash.finalize_reset());
            // The ordinal lives in the directory, never in the identity of
            // a reusable object. Keep the old numeric file shape for GC.
            let prefix = if self.content_defined {
                0
            } else {
                self.table.len()
            };
            let name = format!("{prefix:04}.{}.bin.gz", &digest[..24]);
            fs::rename(self.dir.join(".writing"), self.dir.join(&name))?;
            self.table.push(name);
            // Retain fine reuse for small regions, but keep the directory
            // and manifest bounded when indexing whole states or countries.
            if self.content_defined && self.table.len() == 16 && self.limit == 2 * 1024 * 1024 {
                self.limit = 16 * 1024 * 1024;
            }
            self.used = 0;
        }
        Ok(())
    }
    pub fn append(&mut self, b: &[u8]) -> Result<Ptr> {
        self.append_member(b, false)
    }
    pub fn append_doc(&mut self, b: &[u8]) -> Result<Ptr> {
        // Small JSON documents have little history for a deeper match search.
        self.append_member(b, b.len() <= 1024)
    }
    fn append_member(&mut self, b: &[u8], small_doc: bool) -> Result<Ptr> {
        let data = compress_member(b, small_doc);
        self.append_compressed(&data, b.len())
    }
    pub(crate) fn append_compressed(&mut self, data: &[u8], raw: usize) -> Result<Ptr> {
        if self.used + data.len() > self.limit {
            self.flush()?;
        }
        if self.current.is_none() {
            self.current = Some(BufWriter::with_capacity(
                256 * 1024,
                File::create(self.dir.join(".writing"))?,
            ));
        }
        self.current.as_mut().unwrap().write_all(data)?;
        self.hash.update(data);
        let ptr = Ptr {
            pack: self.table.len(),
            start: self.used,
            len: data.len(),
            raw,
            hash: Sha256::digest(data).into(),
            xxh3: xxhash_rust::xxh3::xxh3_64(data),
        };
        self.used += data.len();
        if self.content_defined && pack_boundary::cut(self.used, data.len(), &ptr.hash, self.limit)
        {
            self.flush()?;
        }
        Ok(ptr)
    }
    pub fn finish(mut self) -> Result<Vec<String>> {
        self.flush()?;
        Ok(self.table)
    }
}

pub struct Directory {
    dir: PathBuf,
    packs: Packs,
    entries: usize,
    pages: Vec<u8>,
    page_count: usize,
    first: String,
    last: String,
    rows: usize,
    page: Vec<u8>,
}
impl Directory {
    pub fn new(dir: PathBuf) -> Result<Self> {
        Ok(Self {
            packs: Packs::new(dir.join("packs"))?,
            dir,
            entries: 0,
            pages: Vec::new(),
            page_count: 0,
            first: String::new(),
            last: String::new(),
            rows: 0,
            page: Vec::new(),
        })
    }
    pub(crate) fn content_defined(mut self, enabled: bool) -> Self {
        self.packs = self.packs.content_defined(enabled);
        self
    }
    pub fn insert(&mut self, key: &str, bytes: &[u8]) -> Result<Ptr> {
        ensure!(
            !key.is_empty() && self.last.encode_utf16().cmp(key.encode_utf16()).is_lt(),
            "unordered directory entry {key}"
        );
        if self.rows == 0 {
            self.first = key.to_string();
        }
        self.last = key.to_string();
        let ptr = self.packs.append(bytes)?;
        self.page.var(0);
        self.page.text(key);
        ptr.encode(&mut self.page, false);
        self.entries += 1;
        self.rows += 1;
        if self.page.len() >= 64000 {
            self.flush()?;
        }
        Ok(ptr)
    }
    fn flush(&mut self) -> Result<()> {
        if self.rows == 0 {
            return Ok(());
        }
        let mut b = b"RFDP".to_vec();
        b.seq(&[2, self.rows]);
        b.append(&mut self.page);
        let (file, _, _) = object(
            &self.dir.join("directory-pages"),
            &format!("{:04}", self.page_count),
            &b,
        )?;
        self.pages.text(&self.first);
        self.pages.text(&self.last);
        self.pages.text(&file);
        self.pages.seq(&[self.rows, b.len()]);
        self.page_count += 1;
        self.rows = 0;
        Ok(())
    }
    pub fn finish(mut self) -> Result<Value> {
        self.flush()?;
        let mut b = b"RFDR".to_vec();
        // An empty Bloom filter means exact lookup in the sorted pages.
        b.seq(&[2, self.entries, self.page_count, 0, 0, 0]);
        b.append(&mut self.pages);
        let (name, digest, size) = object(&self.dir, "directory-root", &b)?;
        let dir = self.dir.file_name().unwrap().to_string_lossy();
        Ok(
            json!({"format":"rfdir-v2","version":2,"root":format!("{dir}/{name}"),"root_hash":digest,"root_bytes":size,"pages":format!("{dir}/directory-pages/"),"pack_table":self.packs.finish()?,"immutable":true,"entries":self.entries,"page_files":self.page_count}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_coding_never_splits_a_surrogate_pair() {
        let mut out = Vec::new();
        front(&mut out, "a𐐀𐐁", "a𐐀𐐂");
        assert_eq!(&out[..2], &[3, 4]);
        assert_eq!(&out[2..], "𐐂".as_bytes());
    }

    #[test]
    fn inserted_member_preserves_following_content_keys_and_pointer_values() -> Result<()> {
        use flate2::read::GzDecoder;
        use std::io::Read;
        let stage = tempfile::tempdir()?;
        let members: Vec<_> = (0u32..300)
            .map(|n| Sha256::digest(n.to_le_bytes()).to_vec())
            .collect();
        let write = |subdir: &str, insert: bool| -> Result<Vec<String>> {
            let dir = stage.path().join(subdir);
            let mut packs = Packs::new(dir.clone())?.content_defined(true);
            packs.limit = 384;
            let mut pointers = vec![];
            for (i, member) in members.iter().enumerate() {
                if insert && i == 10 {
                    packs.append(b"This is one inserted member.")?;
                }
                pointers.push(packs.append(member)?);
            }
            let table = packs.finish()?;
            for (ptr, expected) in pointers.iter().zip(&members) {
                let raw = fs::read(dir.join(&table[ptr.pack]))?;
                assert!(raw.len() <= 384);
                let range = &raw[ptr.start..ptr.start + ptr.len];
                assert_eq!(&Sha256::digest(range)[..], &ptr.hash);
                let mut decoded = vec![];
                GzDecoder::new(range).read_to_end(&mut decoded)?;
                assert_eq!(decoded, *expected);
            }
            Ok(table)
        };
        let before = write("before", false)?;
        let after = write("after", true)?;
        let matches = after.iter().filter(|key| before.contains(key)).count();
        assert!(before.len() > 30 && matches * 10 > before.len() * 9);
        assert_eq!(after, write("again", true)?);
        Ok(())
    }

    #[test]
    fn duplicate_packs_keep_ordinals_and_one_object() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut packs = Packs::new(dir.path().to_owned())?.content_defined(true);
        packs.limit = 16;
        let first = packs.append(b"larger than the pack cap")?;
        let second = packs.append(b"larger than the pack cap")?;
        let table = packs.finish()?;
        assert_eq!(first.pack, 0);
        assert_eq!(second.pack, 1);
        assert_eq!(table[0], table[1]);
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }
}

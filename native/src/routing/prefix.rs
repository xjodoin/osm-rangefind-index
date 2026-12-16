//! A bounded acyclic transducer. Traversing a terminal emits either the
//! current page ordinal or its successor. Sorted input makes every subtree
//! a contiguous interval of pages, even when a page crosses branch boundaries.
use anyhow::Result;
use rf_search::binary::{Directory, Encode, Ptr};

#[derive(Default)]
pub(super) struct PrefixIndex {
    labels: Vec<(String, bool)>,
    pointers: Vec<u8>,
    pages: usize,
}

impl PrefixIndex {
    pub(super) fn full(&self) -> bool {
        self.labels.len() == 512
    }

    pub(super) fn add(&mut self, key: &str, first: bool) {
        self.labels.push((key.to_owned(), first));
    }

    pub(super) fn page(&mut self, ptr: Ptr, rank: usize, rows: usize) {
        self.pages += 1;
        self.pointers
            .seq(&[rank, rows, ptr.pack, ptr.start, ptr.len, ptr.raw]);
        self.pointers.extend(ptr.hash);
    }

    pub(super) fn finish(&mut self, dir: &mut Directory) -> Result<()> {
        if let Some((first, _)) = self.labels.first() {
            let mut raw = b"RFLP\x02".to_vec();
            raw.var(self.pages);
            node(&self.labels, 0, &mut raw);
            raw.append(&mut self.pointers);
            dir.insert(first, &raw)?;
            self.labels.clear();
            self.pages = 0;
        }
        Ok(())
    }
}

// Path compression on raw UTF-8 bytes. Edges may end inside a codepoint.
// Keys stay in UTF-16 order, matching the global directory and tie breakers.
fn node(labels: &[(String, bool)], depth: usize, buf: &mut Vec<u8>) {
    let (first, advance) = &labels[0];
    let first = first.as_bytes();
    let last = labels.last().unwrap().0.as_bytes();
    let end = depth
        + first[depth..]
            .iter()
            .zip(&last[depth..])
            .take_while(|(a, b)| a == b)
            .count();
    let terminal = end == first.len();
    let flag = if terminal {
        1 + usize::from(*advance)
    } else {
        0
    };
    buf.var(((end - depth) << 2) | flag);
    buf.extend(&first[depth..end]);
    let edges = &labels[usize::from(terminal)..];
    let children = || edges.chunk_by(|a, b| a.0.as_bytes()[end] == b.0.as_bytes()[end]);
    buf.var(children().count());
    for group in children() {
        node(group, end, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::super::suggest;
    use anyhow::{Context, Result};
    use flate2::{write::GzEncoder, Compression};
    use rangefind::{engine::Engine, transport::FileTransport};
    use serde_json::json;
    use std::{
        fs,
        io::Write,
        path::{Path, PathBuf},
        rc::Rc,
        time::Instant,
    };

    fn build(out: &Path, paths: &[PathBuf], compact: bool) -> Result<u64> {
        let ids = (0..paths.len()).map(|i| i.to_string()).collect::<Vec<_>>();
        let routing = suggest(out, paths, &ids, compact)?.context("empty suggestion sample")?;
        let authority = &routing["authority"];
        let root = json!({"version":1,"engine":"rangefind","features":{},"total":routing["keys"],
            "directory":authority["autocomplete"]["segments"]["directory"],"authority":authority});
        let raw = serde_json::to_vec(&root)?;
        for f in ["manifest.json", "manifest.min.json"] {
            fs::write(out.join(f), &raw)?;
        }
        let mut size = 0;
        for file in walkdir::WalkDir::new(out) {
            let file = file?;
            if file.file_type().is_file() {
                size += file.metadata()?.len();
            }
        }
        Ok(size)
    }

    fn compare(base: &Path, paths: &[PathBuf], queries: &[String]) -> Result<()> {
        let outputs = [base.join("normal"), base.join("compact")];
        let mut bytes = [0; 2];
        for i in 0..2 {
            bytes[i] = build(&outputs[i], paths, i == 1)?;
        }
        let mut micros = [[vec![], vec![]], [vec![], vec![]]];
        let mut reads = [0; 2];
        let mut transfer = [0; 2];
        let mut hits = 0;
        for (iteration, q) in queries.iter().enumerate() {
            let mut expected = None;
            for i in [iteration % 2, 1 - iteration % 2] {
                let io = Rc::new(FileTransport::new());
                let engine = Engine::open_blocking(
                    io.clone(),
                    &format!("{}/", outputs[i].display()),
                    Default::default(),
                )
                .map_err(|e| anyhow::anyhow!("{e}"))?;
                for times in &mut micros[i] {
                    io.reset_stats();
                    let request = json!({"q":q,"size":8});
                    let start = Instant::now();
                    let mut result = engine
                        .call_blocking("suggest", request)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    times.push(start.elapsed().as_micros());
                    reads[i] += io.stats().requests;
                    transfer[i] += io.stats().bytes;
                    assert_eq!(result["stats"]["exact"], true);
                    result.as_object_mut().unwrap().remove("stats");
                    if let Some(ref first) = expected {
                        assert_eq!(first, &result, "query {q}");
                    } else {
                        if !result["suggestions"].as_array().unwrap().is_empty() {
                            hits += 1;
                        }
                        expected = Some(result);
                    }
                }
            }
        }
        assert!(hits > 0);
        eprintln!("{} prefix comparisons, {hits} hits. Total bytes {bytes:?}, requests {reads:?}, transferred {transfer:?}",queries.len());
        for (i, times) in micros.iter_mut().enumerate() {
            for (warm, v) in times.iter_mut().enumerate() {
                v.sort_unstable();
                eprintln!(
                    "arm={i} warm={warm} us p50={} p95={} p99={}",
                    v[v.len() / 2],
                    v[v.len() * 95 / 100],
                    v[v.len() * 99 / 100]
                );
            }
        }
        Ok(())
    }

    #[test]
    fn prefix_transducer_preserves_ranking_and_provenance() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let src = tmp.path().join("input");
        let work = src.join("_build");
        fs::create_dir_all(&work)?;
        let mut gz = GzEncoder::new(
            fs::File::create(work.join("suggest.jsonl.gz"))?,
            Compression::fast(),
        );
        let mut keys: Vec<String> = (0..1200)
            .map(|i| format!("s|mont{i:04}\0Mont{i:04}"))
            .collect();
        for text in [
            "Montréal",
            "東京",
            "北海道",
            "𐐀radar",
            "möntréal café",
            "École",
            "Ecole",
            "A",
            "ABC",
            "山田",
            "中文",
        ] {
            keys.push(format!(
                "s|{}\0{text}",
                rangefind::authority::suggest_key(text)
            ));
        }
        keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        for (i, key) in keys.iter().enumerate() {
            writeln!(gz, "{}", json!([key, 1 + i % 19, 1, i + 1]))?;
        }
        gz.finish()?;
        let q = [
            "m",
            "montréal",
            "Mont051",
            "Mont0511",
            "Mont0512",
            "Mont0513",
            "mont1199",
            "東京",
            "北",
            "𐐀",
            "ecole",
            "ZZZ",
            "山",
            "中文",
            "a",
        ];
        compare(tmp.path(), &[src], &q.map(String::from))
    }

    #[test]
    #[ignore = "Requires a local directory of suggestion sidecars and prefix queries"]
    fn prefix_transducer_replay() -> Result<()> {
        let source = PathBuf::from(std::env::var("FST_REPLAY")?);
        let mut paths = fs::read_dir(&source)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join("_build").is_dir())
            .collect::<Vec<_>>();
        paths.sort();
        let queries = fs::read_to_string(source.join("queries"))?
            .lines()
            .map(String::from)
            .collect::<Vec<_>>();
        let tmp = tempfile::tempdir()?;
        compare(tmp.path(), &paths, &queries)
    }
}

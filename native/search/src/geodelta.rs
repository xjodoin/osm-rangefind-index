//! Compare quarter-degree blocks in bounded windows. A block is reusable
//! only on exact byte equality of every row in order. Rows crossing a cell or
//! window boundary go through the global ID join, including moves and deletes.
use anyhow::{ensure, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, io::BufRead, path::Path};

#[derive(Deserialize)]
struct Point {
    geo_lat: Option<f64>,
    geo_lon: Option<f64>,
    lat: Option<f64>,
    lon: Option<f64>,
}

fn tile(line: &[u8]) -> u32 {
    let Ok(p) = serde_json::from_slice::<Point>(line) else {
        return 0;
    };
    match (p.geo_lat.or(p.lat), p.geo_lon.or(p.lon)) {
        (Some(y), Some(x)) if y.abs() <= 90. && x.abs() <= 180. => {
            1 + ((y + 90.) * 4.) as u32 * 1441 + ((x + 180.) * 4.) as u32
        }
        _ => 0,
    }
}

#[derive(Default)]
struct Window {
    bytes: Vec<u8>,
    offsets: Vec<usize>,
    total: u32,
    hash: Sha256,
}

impl Window {
    fn fill(&mut self, stream: &mut impl BufRead) -> Result<()> {
        self.bytes.clear();
        self.offsets.clear();
        while self.offsets.len() < 8192 && self.bytes.len() < 8 * 1024 * 1024 {
            let start = self.bytes.len();
            if stream.read_until(b'\n', &mut self.bytes)? == 0 {
                break;
            }
            self.bytes
                .truncate(start + self.bytes[start..].trim_ascii_end().len());
            if start == self.bytes.len() {
                continue;
            }
            self.offsets.push(start);
            self.bytes.push(b'\n');
            self.total += 1;
            ensure!(
                self.total < i32::MAX as u32,
                "too many documents in one shard"
            );
        }
        self.hash.update(&self.bytes);
        Ok(())
    }
    fn line(&self, n: usize) -> &[u8] {
        let end = self.offsets.get(n + 1).copied().unwrap_or(self.bytes.len());
        &self.bytes[self.offsets[n]..end - 1]
    }
    fn summary(self) -> (usize, String) {
        (self.total as usize, hex::encode(self.hash.finalize()))
    }
}

pub(crate) fn compare(
    old: &Path,
    fresh: &Path,
    mut emit: impl FnMut(usize, u32, &[u8]) -> Result<()>,
) -> Result<[(usize, String); 2]> {
    let mut streams = [crate::open_stream(old)?, crate::open_stream(fresh)?];
    let mut windows = [Window::default(), Window::default()];
    loop {
        for (window, stream) in windows.iter_mut().zip(&mut streams) {
            window.fill(stream)?;
        }
        if windows[0].bytes == windows[1].bytes {
            if windows[0].bytes.is_empty() {
                break;
            }
            continue;
        }
        let mut cells: HashMap<u32, [Vec<usize>; 2]> = HashMap::new();
        for (side, w) in windows.iter().enumerate() {
            let other = &windows[1 - side];
            for i in 0..w.offsets.len() {
                let line = w.line(i);
                if i < other.offsets.len() && other.line(i) == line {
                    continue;
                }
                cells.entry(tile(line)).or_default()[side].push(i);
            }
        }
        for pair in cells.values() {
            if pair[0]
                .iter()
                .map(|&i| windows[0].line(i))
                .eq(pair[1].iter().map(|&i| windows[1].line(i)))
            {
                continue;
            }
            for (side, w) in windows.iter().enumerate() {
                for &i in &pair[side] {
                    emit(side, w.total - w.offsets.len() as u32 + i as u32, w.line(i))?;
                }
            }
        }
    }
    Ok(windows.map(Window::summary))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn skip_reordered_cells_preserve_moves_deletes_and_ordinals() -> Result<()> {
        let root = tempfile::tempdir()?;
        let a = root.path().join("a");
        let b = root.path().join("b");
        let doc = |id, lat| format!(r#"{{"id":"{id}","geo_lat":{lat},"geo_lon":1}}"#);
        let old = [doc(1, 10), doc(2, 20), doc(3, 30), doc(4, 40)].join("\n") + "\n";
        let fresh = [doc(2, 20), doc(1, 10), doc(3, 31), doc(5, 50)].join("\n") + "\n";
        std::fs::write(&a, old.replace('\n', "  \r\n  \n"))?;
        std::fs::write(&b, &fresh)?;
        let mut out = vec![];
        let summaries = compare(&a, &b, |s, i, _| {
            out.push((s, i));
            Ok(())
        })?;
        out.sort();
        assert_eq!(out, [(0, 2), (0, 3), (1, 2), (1, 3)]);
        assert_eq!(
            summaries,
            [old, fresh].map(|x| (4, hex::encode(Sha256::digest(x))))
        );
        Ok(())
    }

    #[test]
    fn insert_across_windows_and_reject_truncated_input() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let a = tmp.path().join("old");
        let b = tmp.path().join("new");
        let mut before = String::new();
        for i in 0..8200 {
            before.push_str(&format!(r#"{{"id":"{i}","lat":{},"lon":0}}"#, i % 70));
            before.push('\n');
        }
        std::fs::write(&a, &before)?;
        std::fs::write(&b, format!("{{\"id\":\"extra\"}}\n{before}"))?;
        let mut ids = std::collections::BTreeMap::new();
        let sums = compare(&a, &b, |s, i, line| {
            let id = serde_json::from_slice::<serde_json::Value>(line)?["id"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(id == "extra" || i == id.parse::<u32>()? + s as u32);
            *ids.entry(id).or_insert(0i32) += if s == 0 { -1 } else { 1 };
            Ok(())
        })?;
        assert_eq!((sums[0].0, sums[1].0), (8200, 8201));
        ids.retain(|_, v| *v != 0);
        assert_eq!(
            ids.into_iter().collect::<Vec<_>>(),
            [("extra".to_string(), 1)]
        );
        std::fs::write(&b, [0x1f, 0x8b, 8])?;
        assert!(compare(&a, &b, |_, _, _| Ok(())).is_err());
        Ok(())
    }
}

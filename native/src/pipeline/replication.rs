//! Lossless byte deltas. The previous PBF is only a guess for the new
//! bytes. Never install any reconstruction without the new file's digest.
use super::*;
use reqwest::header::{CONTENT_RANGE, CONTENT_TYPE, RANGE};
use std::{
    io::{Seek, SeekFrom},
    ops::Range,
};

const MIB: u64 = 1024 * 1024;
const MIN: u64 = 256 * 1024;
const MAX: u64 = 64 * MIB;
const STEP: usize = 64 * 1024;
const SAMPLE: usize = 32;
const BATCH: usize = 192;

fn allowance(config: &Value) -> Result<u64> {
    let total = std::env::var("PBF_DELTA_CACHE_MIB")
        .ok()
        .map(|s| s.parse::<u64>())
        .transpose()
        .context("invalid PBF_DELTA_CACHE_MIB")?
        .unwrap_or(0)
        .checked_mul(MIB)
        .context("PBF cache too large")?;
    let count = config["regions"].as_array().map_or(1, Vec::len).max(1);
    Ok(MAX.min(total / count as u64))
}

fn trim(dir: &Path, keep: &HashSet<String>, max: u64) -> Result<()> {
    if !dir.try_exists()? {
        return Ok(());
    }
    ensure!(dir.symlink_metadata()?.is_dir(), "invalid delta directory");
    for entry in fs::read_dir(dir)? {
        let f = entry?;
        let name = f.file_name();
        let name = name.to_string_lossy();
        if name.strip_suffix(".seed").is_some_and(valid_id)
            && f.file_type()?.is_file()
            && (!keep.contains(name.as_ref()) || f.metadata()?.len() > max)
        {
            fs::remove_file(f.path())?;
        }
    }
    Ok(())
}

pub(super) fn purge(dir: &Path) -> Result<()> {
    trim(dir, &HashSet::new(), 0)
}

pub(super) fn prepare(work: &Path, config: &Value, reserve: u64) -> Result<()> {
    let dir = work.join("pbf-seeds");
    let max = allowance(config)?;
    if max < MIN || room(work, reserve, 1024 * MIB).is_err() {
        return purge(&dir);
    }
    let keep = config["regions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["pbf"].is_null())
        .map(|r| format!("{}.seed", id(r)))
        .collect();
    trim(&dir, &keep, max)
}

pub(super) struct Seed {
    pub dir: PathBuf,
    name: String,
    max: u64,
}
impl Seed {
    pub(super) fn plan(job: &Job, k: &str) -> Result<Option<Self>> {
        let max = allowance(&job.config)?;
        Ok((max >= MIN).then(|| Self {
            dir: job.work.join("pbf-seeds"),
            name: format!("{k}.seed"),
            max,
        }))
    }
    pub(super) fn acquire(
        &self,
        input: &Input,
        client: &Client,
        budget: &Budget,
        reserve: u64,
        check: &impl Fn() -> Result<()>,
    ) -> Result<()> {
        let path = self.dir.join(&self.name);
        let eligible = (MIN..=self.max).contains(&input.size) && !input.modified.is_empty();
        let marker = input.path.with_extension("identity");
        let complete = input.path.metadata().is_ok_and(|m| m.len() == input.size)
            && load(&marker, Value::Null)? == input.key;
        if eligible
            && !complete
            && !input.resume_path().exists()
            && self.dir.symlink_metadata().is_ok_and(|m| m.is_dir())
            && path
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.len() <= self.max)
        {
            let result =
                budget.with_room(input.path.parent().unwrap(), reserve, input.size, || {
                    delta(input, client, &path, check)
                });
            if let Err(e) = result {
                check()?;
                eprintln!(
                    "{}: delta unavailable, falling back to full PBF: {e:#}",
                    self.name
                );
            }
        }
        // The ordinary acquisition path recognizes an installed delta's
        // marker and always takes precedence for pending resume files.
        retry(|| input.acquire(client, budget, reserve, check), check)?;
        if eligible && budget.available(self.dir.parent().unwrap(), reserve, 1024 * MIB) {
            if let Err(e) = self.retain(&path, &input.path) {
                eprintln!("{}: skipped PBF seed: {e:#}", self.name);
            }
        }
        Ok(())
    }

    fn retain(&self, path: &Path, source: &Path) -> Result<()> {
        fs::create_dir_all(&self.dir)?;
        ensure!(
            self.dir.symlink_metadata()?.is_dir(),
            "invalid seed directory"
        );
        if path.try_exists()? {
            fs::remove_file(path)?;
        }
        // Immutable input replaced by rename. Hard linking uses no extra
        // space while the region worker still needs the downloaded file.
        fs::hard_link(source, path)?;
        Ok(())
    }
}

fn take<'a>(data: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (head, rest) = data
        .split_at_checked(n)
        .context("truncated range response")?;
    *data = rest;
    Ok(head)
}

fn multipart<'a>(
    mut data: &'a [u8],
    boundary: &str,
    ranges: &[Range<usize>],
    len: usize,
) -> Result<Vec<&'a [u8]>> {
    ensure!(
        !boundary.is_empty() && boundary.len() <= 128,
        "invalid boundary"
    );
    let mut out = Vec::with_capacity(ranges.len());
    let start = format!("--{boundary}\r\n");
    data = data.strip_prefix(b"\r\n").unwrap_or(data);
    for r in ranges {
        data = data
            .strip_prefix(start.as_bytes())
            .context("invalid multipart boundary")?;
        let pos = memchr::memmem::find(&data[..data.len().min(2048)], b"\r\n\r\n")
            .context("missing range header")?;
        let header = std::str::from_utf8(take(&mut data, pos + 4)?)?;
        let mut values = header
            .lines()
            .filter_map(|l| l.split_once(':'))
            .filter(|(k, _)| k.eq_ignore_ascii_case("content-range"));
        let expected = format!("bytes {}-{}/{len}", r.start, r.end - 1);
        ensure!(
            values.next().is_some_and(|(_, v)| v.trim() == expected) && values.next().is_none(),
            "unexpected multipart range"
        );
        out.push(take(&mut data, r.len())?);
        data = data
            .strip_prefix(b"\r\n")
            .context("missing range separator")?;
    }
    ensure!(
        data.strip_suffix(b"\r\n").unwrap_or(data) == format!("--{boundary}--").as_bytes(),
        "incomplete multipart response"
    );
    Ok(out)
}

struct Transfer<'a> {
    client: &'a Client,
    input: &'a Input,
    size: usize,
    received: usize,
    check: &'a dyn Fn() -> Result<()>,
}
impl Transfer<'_> {
    fn ranges(&mut self, ranges: &[Range<usize>]) -> Result<Vec<u8>> {
        (self.check)()?;
        let request = ranges
            .iter()
            .map(|r| format!("{}-{}", r.start, r.end - 1))
            .collect::<Vec<_>>()
            .join(",");
        let response = self
            .client
            .get(self.input.url.as_ref().unwrap())
            .header(RANGE, format!("bytes={request}"))
            .timeout(Duration::from_secs(120))
            .send()?;
        ensure!(
            response.status() == reqwest::StatusCode::PARTIAL_CONTENT
                && response
                    .headers()
                    .get(LAST_MODIFIED)
                    .and_then(|v| v.to_str().ok())
                    == Some(&self.input.modified)
                && self.input.key
                    == digest(&json!([
                        self.input.url,
                        self.input.modified,
                        self.input.size,
                        response
                            .headers()
                            .get(ETAG)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                    ])),
            "range unsupported or changed"
        );
        let boundary = if ranges.len() == 1 {
            let r = &ranges[0];
            let expected = format!("bytes {}-{}/{}", r.start, r.end - 1, self.size);
            ensure!(
                response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    == Some(&expected),
                "unexpected range"
            );
            None
        } else {
            let content = response
                .headers()
                .get(CONTENT_TYPE)
                .context("missing range type")?
                .to_str()?;
            let value = content
                .strip_prefix("multipart/byteranges;")
                .context("not multipart")?
                .trim()
                .strip_prefix("boundary=")
                .context("missing boundary")?;
            Some(value.trim_matches('"').to_owned())
        };
        let length = ranges.iter().map(Range::len).sum::<usize>();
        let max = length + 2048 * ranges.len() + 256;
        let mut raw = Vec::with_capacity(length);
        let mut reader = response.take((max + 1) as u64);
        let mut buf = [0u8; 65536];
        loop {
            (self.check)()?;
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            self.received += n;
            raw.extend_from_slice(&buf[..n]);
        }
        ensure!(raw.len() <= max, "oversized range");
        if let Some(boundary) = boundary {
            return Ok(multipart(&raw, &boundary, ranges, self.size)?.concat());
        }
        ensure!(raw.len() == length, "short range");
        Ok(raw)
    }
}

// Sample both ends of a chunk in the new file. Search near that offset in
// the seed, tolerating shifts from changed compressed blocks. Matching
// endpoints only nominate bytes for reuse, the final checksum decides.
fn plan(data: &[u8], start: usize, probes: &[u8]) -> Vec<Option<usize>> {
    let mut result = Vec::new();
    for (i, pair) in probes
        .chunks_exact(SAMPLE)
        .zip(probes.chunks_exact(SAMPLE).skip(1))
        .enumerate()
    {
        let offset = start + i * STEP;
        let left = offset.saturating_sub(2 * STEP).min(data.len());
        let right = (offset + 2 * STEP + SAMPLE).min(data.len());
        let at = memchr::memmem::find(&data[left..right], pair.0)
            .map(|p| p + left)
            .filter(|p| data.get(p + STEP..p + STEP + SAMPLE) == Some(pair.1));
        result.push(at);
    }
    result
}

fn delta(
    input: &Input,
    client: &Client,
    seed: &Path,
    check: &impl Fn() -> Result<()>,
) -> Result<usize> {
    check()?;
    let size = input.size as usize;
    ensure!(
        (MIN..=MAX).contains(&input.size),
        "PBF outside delta limits"
    );
    let mut old = File::open(seed)?;
    ensure!(old.metadata()?.len() <= MAX, "seed too large");
    let mut tx = Transfer {
        client,
        input,
        size,
        received: 0,
        check,
    };
    let mut offsets = Vec::new();
    let probes = (0..=size - SAMPLE)
        .step_by(STEP)
        .map(|p| p..p + SAMPLE)
        .collect::<Vec<_>>();
    for start in (0..probes.len() - 1).step_by(BATCH - 1) {
        let rs = &probes[start..probes.len().min(start + BATCH)];
        let samples = tx.ranges(rs)?;
        let left = (start * STEP).saturating_sub(2 * STEP);
        old.seek(SeekFrom::Start(left as u64))?;
        let mut window = Vec::with_capacity((rs.len() + 4) * STEP);
        Read::by_ref(&mut old)
            .take(((rs.len() + 4) * STEP) as u64)
            .read_to_end(&mut window)?;
        offsets.extend(
            plan(&window, start * STEP - left, &samples)
                .into_iter()
                .map(|p| p.map(|n| n + left)),
        );
        if start == 0 {
            // The replication sequence and timestamp inside the PBF header
            // change even when the outer BlobHeader bytes are identical.
            offsets[0] = None;
            // Stop after one sample batch on heavily repacked extracts.
            ensure!(
                offsets.iter().flatten().count() * 20 >= offsets.len(),
                "insufficient matching bytes after {} probe bytes",
                tx.received
            );
        }
    }
    let reused = offsets.iter().flatten().count() * STEP;
    eprintln!(
        "PBF delta: {reused} of {size} bytes matched, {} bytes probed",
        tx.received
    );
    ensure!(
        reused >= size / 20 && reused > tx.received,
        "insufficient matching bytes"
    );
    check()?;
    let expected = input.checksum(client, input.url.as_ref().unwrap())?;
    let mut part = tempfile::NamedTempFile::new_in(input.path.parent().unwrap())?;
    let mut hash = md5::Md5::new();
    let mut write = |bytes: &[u8]| -> Result<()> {
        hash.update(bytes);
        part.write_all(bytes)?;
        Ok(())
    };
    // Always transfer the trailing partial chunk and coalesce adjacent
    // misses. Keep both requests and responses bounded independently.
    offsets.push(None);
    let mut buf = [0u8; STEP];
    for (i, group) in offsets.chunks(64).enumerate() {
        let base = i * 64 * STEP;
        let mut gaps: Vec<Range<usize>> = Vec::new();
        for (j, offset) in group.iter().enumerate() {
            if offset.is_none() {
                let start = base + j * STEP;
                let end = if start + STEP + SAMPLE > size {
                    size
                } else {
                    start + STEP
                };
                if let Some(gap) = gaps.last_mut().filter(|g| g.end == start) {
                    gap.end = end
                } else {
                    gaps.push(start..end)
                }
            }
        }
        let fresh = if gaps.is_empty() {
            vec![]
        } else {
            tx.ranges(&gaps)?
        };
        let mut bytes = &fresh[..];
        for (j, offset) in group.iter().enumerate() {
            check()?;
            if let Some(offset) = offset {
                old.seek(SeekFrom::Start(*offset as u64))?;
                old.read_exact(&mut buf)?;
                write(&buf)?;
            } else {
                let remaining = size - base - j * STEP;
                write(take(
                    &mut bytes,
                    if remaining < STEP + SAMPLE {
                        remaining
                    } else {
                        STEP
                    },
                )?)?;
            }
        }
        ensure!(bytes.is_empty(), "unexpected trailing bytes");
    }
    ensure!(
        part.as_file().metadata()?.len() == input.size
            && expected.eq_ignore_ascii_case(&hex::encode(hash.finalize())),
        "delta checksum mismatch"
    );
    check()?;
    part.as_file().sync_all()?;
    let marker = input.path.with_extension("identity");
    if marker.try_exists()? {
        fs::remove_file(&marker)?;
    }
    part.persist(&input.path)?;
    save(&marker, &json!(input.key))?;
    eprintln!(
        "[{}] verified PBF delta {}: {} of {size} bytes transferred, {reused} reused",
        now(),
        seed.display(),
        tx.received
    );
    Ok(tx.received)
}

#[cfg(test)]
mod tests;

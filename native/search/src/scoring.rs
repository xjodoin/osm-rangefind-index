//! Frozen rfscoringstats-v1 statistics with sorted, independently compressed rfdf-v1 blocks.
use super::{
    analysis::{Terms, FIELD_NAMES},
    binary::{compressed, Encode},
    runs::Runs,
    scan,
};
use anyhow::{ensure, Context, Result};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

#[derive(Default)]
pub struct Measure {
    pub total: usize,
    pub lengths: [u64; 4],
    bbox: Option<[f64; 4]>,
}
impl Measure {
    pub fn add(&mut self, doc: &Value, terms: &Terms) {
        self.add_lengths(doc, terms.lengths);
    }
    pub fn add_lengths(&mut self, doc: &Value, lengths: [u64; 4]) {
        self.total += 1;
        for (i, n) in lengths.iter().enumerate() {
            self.lengths[i] += n;
        }
        if let (Some(lat), Some(lon)) = (doc["geo_lat"].as_f64(), doc["geo_lon"].as_f64()) {
            let b = self.bbox.get_or_insert([lat, lon, lat, lon]);
            b[0] = b[0].min(lat);
            b[1] = b[1].min(lon);
            b[2] = b[2].max(lat);
            b[3] = b[3].max(lon);
        }
    }
    pub fn avg(&self) -> [f64; 4] {
        self.lengths
            .map(|n| (n as f64 / self.total.max(1) as f64).max(1.))
    }
    pub fn totals(&self) -> Value {
        FIELD_NAMES
            .into_iter()
            .zip(self.lengths.map(Value::from))
            .collect()
    }
    pub fn read_corpus(path: &Path) -> Result<Self> {
        let mut m = Measure::default();
        scan(path, |_, doc| {
            m.add(&doc, &Terms::new(&doc));
            Ok(())
        })?;
        Ok(m)
    }
}

#[derive(Serialize, Deserialize)]
struct Block {
    first: String,
    offset: u64,
    length: usize,
    terms: usize,
}
#[derive(Serialize, Deserialize)]
struct Header {
    format: String,
    terms: usize,
    blocks: Vec<Block>,
}
struct FrequencyWriter {
    data: BufWriter<File>,
    header: Header,
    bytes: Vec<u8>,
    first: String,
    offset: u64,
    count: usize,
}
impl FrequencyWriter {
    fn new(file: File) -> Self {
        Self {
            data: BufWriter::new(file),
            header: Header {
                format: "rfdf-v1".into(),
                terms: 0,
                blocks: vec![],
            },
            bytes: vec![],
            first: String::new(),
            offset: 0,
            count: 0,
        }
    }
    fn add(&mut self, key: &str, count: usize) -> Result<()> {
        if self.count == 0 {
            self.first = key.into();
        }
        self.bytes.text(key);
        self.bytes.var(count);
        self.count += 1;
        if self.count == 2048 {
            self.flush()?;
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        if self.count > 0 {
            let data = compressed(&self.bytes);
            self.data.write_all(&data)?;
            self.header.blocks.push(Block {
                first: std::mem::take(&mut self.first),
                offset: self.offset,
                length: data.len(),
                terms: self.count,
            });
            self.header.terms += self.count;
            self.offset += data.len() as u64;
            self.bytes.clear();
            self.count = 0;
        }
        Ok(())
    }
    fn finish(mut self, out: &Path) -> Result<usize> {
        self.flush()?;
        self.data.flush()?;
        let mut f = File::create(out)?;
        let header = serde_json::to_vec(&self.header)?;
        f.write_all(&u32::try_from(header.len())?.to_le_bytes())?;
        f.write_all(&header)?;
        let d = self.data.get_mut();
        d.rewind()?;
        std::io::copy(d, &mut f)?;
        f.sync_all()?;
        Ok(self.header.terms)
    }
}

pub fn stats(inputs: &[(String, PathBuf)], output: &Path) -> Result<()> {
    ensure!(!inputs.is_empty(), "no corpus inputs");
    let path = if output.extension().is_some_and(|x| x == "json") {
        output.to_path_buf()
    } else {
        output.join("scoring-stats.json")
    };
    let dir = path.parent().context("invalid scoring path")?;
    fs::create_dir_all(dir)?;
    let mut global = Measure::default();
    let mut sources = Vec::new();
    for (id, input) in inputs {
        let m = Measure::read_corpus(input)?;
        global.total += m.total;
        for (i, n) in m.lengths.into_iter().enumerate() {
            global.lengths[i] += n;
        }
        sources.push(json!({"id":id,"input":input,"total":m.total,"bbox":m.bbox}));
    }
    let avg = global.avg();
    let scratch = tempfile::Builder::new().prefix("rf-df-").tempdir_in(dir)?;
    let mut runs = Runs::new(scratch.path().join("runs"))?;
    let mut accum = HashMap::<String, u32>::new();
    let spill = |map: &mut HashMap<String, u32>, runs: &mut Runs| -> Result<()> {
        for (k, n) in map.drain() {
            runs.push(k, 0, n)?;
        }
        Ok(())
    };
    for (_, input) in inputs {
        scan(input, |_, doc| {
            for key in Terms::new(&doc).scores(avg).into_keys() {
                *accum.entry(key).or_default() += 1;
            }
            if accum.len() >= 1_000_000 {
                spill(&mut accum, &mut runs)?;
            }
            Ok(())
        })?;
    }
    spill(&mut accum, &mut runs)?;
    drop(accum);
    let mut writer = FrequencyWriter::new(tempfile::tempfile_in(scratch.path())?);
    let mut prev = String::new();
    let mut count = 0;
    runs.drain(|key, _, n| {
        if prev != key {
            if count > 0 {
                writer.add(&prev, count)?;
            }
            prev = key;
            count = 0;
        }
        count += n as usize;
        Ok(())
    })?;
    if count > 0 {
        writer.add(&prev, count)?;
    }
    let df = scratch.path().join("df");
    let terms = writer.finish(&df)?;
    // A stats file always refers to an immutable complete table, even if a
    // process dies between publishing the table and swapping the JSON.
    let mut hash = sha2::Sha256::default();
    std::io::copy(&mut File::open(&df)?, &mut hash)?;
    let name = format!(
        "scoring-stats-df.{}.bin",
        &hex::encode(sha2::Digest::finalize(hash))[..24]
    );
    let lens: Value = FIELD_NAMES.into_iter().zip(avg.map(Value::from)).collect();
    let summary = json!({"format":"rfscoringstats-v1","total":global.total,"field_totals":global.totals(),"avg_field_lengths":lens,"df_file":name,"df_terms":terms,"analysis":rangefind::analysis::default_analysis_profile(),"inputs":sources});
    let tmp = scratch.path().join("summary");
    fs::write(&tmp, serde_json::to_vec(&summary)?)?;
    fs::rename(df, dir.join(name))?;
    fs::rename(tmp, path)?;
    Ok(())
}

fn var(bytes: &mut &[u8]) -> Result<usize> {
    let mut n = 0usize;
    for shift in (0..63).step_by(7) {
        let (&x, tail) = bytes.split_first().context("truncated df")?;
        *bytes = tail;
        n |= ((x & 127) as usize) << shift;
        if x < 128 {
            return Ok(n);
        }
    }
    anyhow::bail!("invalid df varint")
}
struct Df {
    file: File,
    base: u64,
    header: Header,
    loaded: Option<usize>,
    map: HashMap<String, usize>,
}
impl Df {
    fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let mut prefix = [0; 4];
        file.read_exact(&mut prefix)?;
        let n = u32::from_le_bytes(prefix) as usize;
        ensure!(n as u64 <= file.metadata()?.len(), "invalid df header");
        let mut raw = vec![0; n];
        file.read_exact(&mut raw)?;
        let header: Header = serde_json::from_slice(&raw)?;
        ensure!(header.format == "rfdf-v1", "invalid df format");
        Ok(Self {
            file,
            base: (n + 4) as u64,
            header,
            loaded: None,
            map: HashMap::new(),
        })
    }
    fn get(&mut self, key: &str) -> Result<Option<usize>> {
        let blocks = &self.header.blocks;
        let i = blocks.partition_point(|b| !b.first.encode_utf16().cmp(key.encode_utf16()).is_gt());
        if i == 0 {
            return Ok(None);
        }
        if self.loaded != Some(i) {
            let block = &blocks[i - 1];
            self.file.seek(SeekFrom::Start(self.base + block.offset))?;
            let mut raw = vec![];
            GzDecoder::new((&mut self.file).take(block.length as u64)).read_to_end(&mut raw)?;
            let mut buf = raw.as_slice();
            self.map.clear();
            for _ in 0..block.terms {
                let n = var(&mut buf)?;
                let (k, next) = buf.split_at_checked(n).context("truncated scoring key")?;
                buf = next;
                let df = var(&mut buf)?;
                self.map.insert(std::str::from_utf8(k)?.into(), df);
            }
            ensure!(buf.is_empty(), "invalid df block");
            self.loaded = Some(i);
        }
        Ok(self.map.get(key).copied())
    }
}
pub struct Scoring {
    pub avg: [f64; 4],
    total: usize,
    df: Option<Df>,
}
impl Scoring {
    pub fn new(input: &Path, config: &Value) -> Result<Self> {
        if let Some(name) = config["scoringStats"].as_str().filter(|s| !s.is_empty()) {
            let path = Path::new(name);
            let summary: Value = serde_json::from_reader(File::open(path)?)?;
            ensure!(
                summary["format"] == "rfscoringstats-v1",
                "unsupported scoring stats"
            );
            let mut avg = [1.; 4];
            for (i, key) in FIELD_NAMES.into_iter().enumerate() {
                avg[i] = summary["avg_field_lengths"][key]
                    .as_f64()
                    .context("missing field average")?;
            }
            let total = summary["total"].as_u64().context("missing total")? as usize;
            let df = path.with_file_name(
                summary["df_file"]
                    .as_str()
                    .context("missing df reference")?,
            );
            Ok(Self {
                avg,
                total,
                df: Some(Df::open(&df)?),
            })
        } else {
            let m = Measure::read_corpus(input)?;
            Ok(Self {
                avg: m.avg(),
                total: m.total,
                df: None,
            })
        }
    }
    pub fn idf(&mut self, key: &str, local: usize) -> Result<f64> {
        let n = match &mut self.df {
            Some(df) => df.get(key)?.unwrap_or(local),
            None => local,
        };
        Ok((((self.total as f64) - (n as f64) + 0.5) / (n as f64 + 0.5)).ln_1p())
    }
}

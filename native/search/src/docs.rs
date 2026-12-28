use crate::analysis::strings;
use crate::binary::{object, Directory, Encode, Packs, Ptr};
use crate::page_compression::{Batch, Pool};
use anyhow::{Context, Result};
use flate2::{write::GzEncoder, Compression};
use rustc_hash::FxHashMap;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};

mod spatial;
mod street;

const CHUNK: usize = 2048;
const FACETS: [&str; 17] = [
    "category",
    "type",
    "brand",
    "cuisine",
    "wheelchair",
    "toilets_wheelchair",
    "internet_access",
    "outdoor_seating",
    "takeaway",
    "delivery",
    "drive_through",
    "reservation",
    "payment_cash",
    "payment_cards",
    "payment_contactless",
    "fee",
    "access",
];
const NUMBERS: [&str; 4] = ["population", "prominence", "location.lat", "location.lon"];
const NUMBER_KEYS: [&str; 4] = ["population", "prominence", "geo_lat", "geo_lon"];
const DISPLAY: &[&str] = &[
    "name",
    "address",
    "house_number",
    "street",
    "unit",
    "suburb",
    "city",
    "district",
    "state",
    "postcode",
    "country",
    "url",
    "source",
    "category",
    "type",
    "lat",
    "lon",
    "bbox",
    "address_count",
    "sample_count",
    "population",
    "prominence",
    "details",
    "geometry",
    "_address_range_start",
    "_address_range_end",
    "_address_range_step",
    "_address_range_geometry",
    "_address_range_kind",
    "_address_range_inclusion",
];

pub fn payload(doc: &Value, index: u32) -> Result<Value> {
    let id = doc["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("missing place identifier")?;
    let mut display = json!({"id":id,"index":index});
    for &field in DISPLAY {
        if let Some(v) = doc.get(field).filter(|v| !v.is_null() && **v != "") {
            display[field] = v.clone();
        }
    }
    display["title"] = json!(doc["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(id));
    if display["url"].is_null() {
        display["url"] = json!("");
    }
    Ok(display)
}

const PAGE_SIZES: [usize; 3] = [8, 16, 32];
pub(crate) const ORDINAL_MAP: &str = "rf-id-map-ordinal-v1";
fn supported(size: &Value) -> bool {
    PAGE_SIZES.iter().any(|&n| *size == n)
}
pub(crate) fn adaptive(config: &Value) -> bool {
    grouped(config) && config["adaptiveDocPages"] == true
}
fn mixed(config: &Value) -> bool {
    adaptive(config) && config["mixedDocPages"] == true
}
pub fn grouped(config: &Value) -> bool {
    // Spatial capsules re-read individual display members in KD order.
    supported(&config["docPageSize"]) && config["overrides"]["geoCapsules"] != true
}

/// A generation must use the requested display layout. Directory presence
/// alone is insufficient after an interrupted local prune.
pub(crate) fn reusable(dir: &Path, docs: &Value, config: &Value, remote: bool) -> bool {
    let grouped = grouped(config);
    let (folder, pointers) = if grouped {
        let pages = &docs["pages"];
        if pages["compression"] == "gzip-or-zstd-v2" && config["zstdPagesV2"] != true {
            return false;
        }
        let encoding = pages["encoding"].as_str().unwrap_or_default();
        let encoding = if let Some(inner) = encoding.strip_prefix("spatial-v2+") {
            if config["spatialPagesV2"] != true || pages["pointers"]["order"] != "hilbert-96-v2" {
                return false;
            }
            inner
        } else {
            encoding
        };
        // Upgrades can still read old generations. On rollback every
        // generation must be readable without the numeric extension.
        if let Some(marker) = pages.get("numeric_deltas") {
            if marker != NUMERIC_DELTAS || !mixed(config) || config["numericDocDeltas"] != true {
                return false;
            }
        }
        if !docs["pointers"].is_null()
            || !(supported(&pages["page_size"]) || pages["page_size"] == 24)
            || !(encoding == "rfdocpagecols-v1"
                || (encoding == ADDRESS_ENCODING
                    && (config["addressPagesV2"] == true || config["streetPagesV3"] == true))
                || (encoding == STREET_ENCODING && config["streetPagesV3"] == true))
        {
            return false;
        }
        ("docs/page-packs", &pages["pointers"])
    } else {
        if !docs["pages"].is_null() {
            return false;
        }
        ("docs/packs", &docs["pointers"])
    };
    if let Some(extras) = docs.get("extras") {
        if !grouped
            || extras["encoding"] != "rfdocpagecols-v1"
            || extras["packs_path"] != "docs/extra-packs/"
            || !pointers_available(dir, "docs/extra-packs", &extras["pointers"], remote)
        {
            return false;
        }
    }
    pointers_available(dir, folder, pointers, remote)
}

fn pointers_available(dir: &Path, folder: &str, pointers: &Value, remote: bool) -> bool {
    let Some(file) = pointers["file"].as_str() else {
        return false;
    };
    let Some(packs) = pointers["pack_table"].as_array() else {
        return false;
    };
    !packs.is_empty()
        && (remote
            || (dir.join(file).is_file()
                && packs.iter().all(|name| {
                    name.as_str()
                        .is_some_and(|name| dir.join(folder).join(name).is_file())
                })))
}

// Each contiguous segment advertises a single page size. Keep only
// the first sixteen groups of eight encoded rows and probe their compressed
// lengths, preserving column boundaries. This needs no second corpus scan.
type Columns8 = Vec<Column>;
const STREET_ENCODING: &str = "rfdocpagecols-v3";
const ADDRESS_ENCODING: &str = "rfdocpagecols-v2";
const NUMERIC_DELTAS: &str = "zigzag-i32-e7-v1";

// Keep numeric offsets until the page size is known. Predictors always
// start at zero for each column of a physical page, even when the chosen
// page joins several sample groups.
#[derive(Clone, Default)]
struct Column {
    bytes: Vec<u8>,
    numbers: Vec<usize>,
    coordinate: bool,
    previous_string: Option<(usize, usize)>,
}
// Match the exact UTF-8 output of civic enrichment. Unit spelling, leading
// zeroes and punctuation are significant. Use a literal on any deviation.
fn civic_matches(row: &Value, mut text: &str) -> bool {
    for (field, separator) in [
        ("unit", "-"),
        ("house_number", " "),
        ("street", ""),
        ("city", ", "),
        ("state", ", "),
        ("postcode", ", "),
        ("country", ", "),
    ] {
        let Some(value) = row[field].as_str().filter(|s| !s.is_empty()) else {
            if matches!(field, "street" | "house_number") {
                return false;
            }
            continue;
        };
        let tail = if matches!(field, "unit" | "house_number") {
            text.strip_prefix(value)
                .and_then(|s| s.strip_prefix(separator))
        } else {
            text.strip_prefix(separator)
                .and_then(|s| s.strip_prefix(value))
        };
        let Some(tail) = tail else {
            return false;
        };
        text = tail;
    }
    text.is_empty()
}
impl Column {
    // The first value after each sample boundary is literal. No reference
    // can escape a physical page, even when sample groups are merged.
    fn template(&mut self, row: &Value, field: &str, first: bool) -> bool {
        let Some(text) = row[field].as_str() else {
            self.previous_string = None;
            return false;
        };
        if matches!(field, "name" | "address")
            && !text.is_empty()
            && Some(text) == row["title"].as_str()
        {
            self.bytes.push(8);
            return true;
        }
        if field == "url"
            && text
                .strip_prefix("https://www.openstreetmap.org/")
                .is_some_and(|id| !id.is_empty() && Some(id) == row["id"].as_str())
        {
            self.bytes.push(9);
            return true;
        }
        if matches!(field, "title" | "address") && civic_matches(row, text) {
            self.bytes.push(10);
            return true;
        }
        if matches!(
            field,
            "street"
                | "suburb"
                | "city"
                | "district"
                | "state"
                | "postcode"
                | "country"
                | "source"
                | "category"
                | "type"
        ) && text.len() <= 4096
        {
            if !first
                && self.previous_string.is_some_and(|(offset, len)| {
                    len == text.len() && &self.bytes[offset..offset + len] == text.as_bytes()
                })
            {
                self.bytes.push(11);
            } else {
                self.bytes.push(4);
                self.bytes.text(text);
                self.previous_string = Some((self.bytes.len() - text.len(), text.len()));
            }
            return true;
        }
        self.previous_string = None;
        false
    }

    fn add(&mut self, value: &Value, field: &str, deltas: bool) -> Result<()> {
        if deltas && value.is_number() {
            self.numbers.push(self.bytes.len());
            self.coordinate = matches!(field, "lat" | "lon");
        }
        crate::capsules::value(&mut self.bytes, value)
    }
    fn write(&self, out: &mut Vec<u8>, previous: &mut i32) {
        let mut pos = 0;
        let scale = if self.coordinate { 1e7 } else { 1. };
        for &offset in &self.numbers {
            let end = offset + 9;
            debug_assert_eq!(self.bytes[offset], 3);
            let value = f64::from_le_bytes(self.bytes[offset + 1..end].try_into().unwrap());
            let scaled = (value * scale).round() as i32;
            // Escape to the original f64 when precision, signed zero or
            // an i32 subtraction would be lost. Escapes never advance state.
            if (scaled as f64 / scale).to_bits() != value.to_bits() {
                continue;
            }
            let Some(change) = scaled.checked_sub(*previous) else {
                continue;
            };
            out.extend_from_slice(&self.bytes[pos..offset]);
            out.push(7);
            out.zig(change);
            *previous = scaled;
            pos = end;
        }
        out.extend_from_slice(&self.bytes[pos..]);
    }
    fn prepend(&mut self, prefix: &Self) {
        self.previous_string = None;
        self.bytes.splice(..0, prefix.bytes.iter().copied());
        for pos in &mut self.numbers {
            *pos += prefix.bytes.len();
        }
        self.numbers.splice(..0, prefix.numbers.iter().copied());
        self.coordinate |= prefix.coordinate;
    }
}
const MIN_PAGE: usize = 8;
const SAMPLE_GROUPS: usize = 16;
// 96 rows divide evenly into 8, 16, 24 and 32-row trial pages.
const CIVIC_GROUPS: usize = 12;
const SAMPLE_BYTES: usize = 256 * 1024;
struct Sample {
    groups: Vec<Columns8>,
    bytes: usize,
    mode: SampleMode,
}
enum SampleMode {
    General { mostly_civic: bool },
    CivicTail,
}
impl Sample {
    fn new(config: &Value) -> Self {
        // Imported addresses follow OSM rows. A short OSM prefix is not
        // representative if civic imports make up at least 75% of the shard.
        let mostly_civic = matches!((config["docs"].as_u64(),config["osmDocs"].as_u64()),
            (Some(n),Some(osm)) if n>0 && osm<=n/4);
        Self {
            groups: Vec::new(),
            bytes: 0,
            mode: SampleMode::General { mostly_civic },
        }
    }

    fn civic() -> Self {
        Self {
            groups: Vec::new(),
            bytes: 0,
            mode: SampleMode::CivicTail,
        }
    }

    fn target(&self) -> usize {
        if matches!(self.mode, SampleMode::CivicTail) {
            CIVIC_GROUPS
        } else {
            SAMPLE_GROUPS
        }
    }

    fn page(groups: &[Columns8], address_v2: bool) -> Vec<u8> {
        let fields = groups[0].len();
        let mut raw = Vec::with_capacity(
            16 + groups
                .iter()
                .flatten()
                .map(|col| col.bytes.len())
                .sum::<usize>(),
        );
        raw.extend_from_slice(b"RFPC");
        raw.seq(&[
            if address_v2 { 2 } else { 1 },
            groups.len() * MIN_PAGE,
            fields,
        ]);
        for field in 0..fields {
            let mut previous = 0;
            for group in groups {
                group[field].write(&mut raw, &mut previous);
            }
        }
        raw
    }

    fn costs(&self, size: usize) -> (usize, usize) {
        let mut total = 0;
        let mut peak = 0;
        for group in self.groups.chunks_exact(size / MIN_PAGE) {
            let len = crate::binary::compressed(&Self::page(group, false)).len();
            total += len;
            peak = peak.max(len);
        }
        (total.div_ceil(self.groups.len() * MIN_PAGE / size), peak)
    }

    fn size(&self) -> usize {
        if self.bytes > SAMPLE_BYTES {
            return MIN_PAGE;
        }
        if matches!(self.mode, SampleMode::CivicTail) {
            // Balance pointer and dictionary overhead against cold random reads.
            // For a short tail only probe sizes with at least one complete page.
            if self.groups.len() < 4 {
                return TAIL_SIZE;
            }
            return [32, 24, 16]
                .into_iter()
                .find(|&size| {
                    let (mean, peak) = self.costs(size);
                    mean <= 1792 && peak <= 2304
                })
                .unwrap_or(MIN_PAGE);
        }
        if self.groups.len() < SAMPLE_GROUPS {
            return MIN_PAGE;
        }
        // A random hit fetches a whole member. Keep typical 16-row reads
        // around 2 KiB or less, falling back for large display records.
        let (mean, peak) = self.costs(16);
        if mean > 2304 || peak > 5120 {
            return MIN_PAGE;
        }
        let (mean, peak) = self.costs(32);
        // A 75% civic tail averaging 1.5 KiB per page leaves up to
        // 3.5 KiB for the remaining quarter at a 2 KiB overall target.
        if (mean <= 1792 && peak <= 3072)
            || (matches!(self.mode, SampleMode::General { mostly_civic: true })
                && mean <= 3584
                && peak <= 5120)
        {
            32
        } else {
            16
        }
    }
}

// Two independent RFPC streams. Primary pages store the zero-based
// extra ordinal as a normal numeric column and null where it is absent.
// The secondary stream only encodes rows with a non-null optional field.
const TAIL_SIZE: usize = 32;
const EXTRA_FIELDS: [&str; 2] = ["details", "geometry"];
const EXTRA_ORDINAL: &str = "_extra";
struct Pages {
    // A partial page may occur immediately before the civic address tail.
    // The second segment begins at a new pointer in the same table.
    prefix: Option<(u32, usize)>,
    cap: usize,
    sample: Option<Sample>,
    size: usize,
    fields: Vec<&'static str>,
    columns: Vec<Column>,
    deltas: bool,
    address_v2: bool,
    street_v3: bool,
    count: usize,
    pool: Pool,
}
impl Pages {
    fn new(config: &Value, extras: bool) -> Result<Self> {
        let split = mixed(config);
        let fields: Vec<_> = if extras {
            EXTRA_FIELDS.to_vec()
        } else {
            ["id", "title"]
                .into_iter()
                .chain(
                    DISPLAY
                        .iter()
                        .copied()
                        .filter(|key| !split || !EXTRA_FIELDS.contains(key)),
                )
                .chain(adaptive(config).then_some("aliases"))
                .chain(split.then_some(EXTRA_ORDINAL))
                .collect()
        };
        let available = std::thread::available_parallelism().map_or(1, usize::from);
        let workers = config["docPageWorkers"]
            .as_u64()
            .filter(|&n| n > 0)
            .map_or(available.saturating_sub(1).clamp(1, 4), |n| n as usize);
        let has_boundary = split && config["osmDocs"].as_u64().is_some();
        let civic = has_boundary && config["osmDocs"] == 0;
        Ok(Self {
            prefix: None,
            cap: if has_boundary && !civic { 16 } else { 32 },
            sample: (adaptive(config) && !extras).then(|| {
                if civic {
                    Sample::civic()
                } else {
                    Sample::new(config)
                }
            }),
            size: if civic || extras {
                TAIL_SIZE
            } else {
                config["docPageSize"].as_u64().unwrap() as usize
            },
            columns: vec![Column::default(); fields.len()],
            deltas: split && !extras && config["numericDocDeltas"] == true,
            address_v2: !extras
                && (config["addressPagesV2"] == true || config["streetPagesV3"] == true),
            street_v3: !extras && config["streetPagesV3"] == true,
            fields,
            count: 0,
            pool: Pool::new(
                if extras { 1 } else { workers },
                !extras && config["zstdPagesV2"] == true,
            )?,
        })
    }
    fn add(&mut self, row: &Value, extra: Option<u32>) -> Result<Option<Batch>> {
        for (column, &field) in self.columns.iter_mut().zip(&self.fields) {
            if field == EXTRA_ORDINAL {
                column.add(&Value::from(extra), field, self.deltas)?;
            } else {
                if self.address_v2 && column.template(row, field, self.count == 0) {
                    continue;
                }
                column.add(&row[field], field, self.deltas)?;
            }
        }
        self.count += 1;
        if let Some(sample) = &mut self.sample {
            if self.count == MIN_PAGE {
                sample.bytes += self
                    .columns
                    .iter()
                    .map(|col| col.bytes.len())
                    .sum::<usize>();
                sample.groups.push(std::mem::replace(
                    &mut self.columns,
                    vec![Column::default(); self.fields.len()],
                ));
                self.count = 0;
                if sample.groups.len() == sample.target() || sample.bytes > SAMPLE_BYTES {
                    return self.resolve();
                }
            }
            Ok(None)
        } else if self.count == self.size {
            self.flush()
        } else {
            Ok(None)
        }
    }

    fn resolve(&mut self) -> Result<Option<Batch>> {
        let Some(sample) = self.sample.take() else {
            return Ok(None);
        };
        self.size = sample.size().min(self.cap);
        let mut ready = Vec::new();
        let groups = sample.groups.chunks_exact(self.size / MIN_PAGE);
        // At EOF a short sample may have complete groups followed by a
        // partial group. They share the same final page and pointer.
        for group in groups.remainder().iter().rev() {
            for (column, prefix) in self.columns.iter_mut().zip(group) {
                column.prepend(prefix);
            }
            self.count += MIN_PAGE;
        }
        for group in groups {
            let bytes = if self.street_v3 {
                street::encode(group, &self.fields, self.size)
            } else {
                None
            }
            .unwrap_or_else(|| Sample::page(group, self.address_v2));
            if let Some(batch) = self.pool.push(bytes)? {
                ready.extend(batch);
            }
        }
        Ok((!ready.is_empty()).then_some(ready))
    }
    fn flush(&mut self) -> Result<Option<Batch>> {
        if self.count == 0 {
            return Ok(None);
        }
        if self.street_v3 {
            if let Some(bytes) = street::encode(
                std::slice::from_ref(&self.columns),
                &self.fields,
                self.count,
            ) {
                for col in &mut self.columns {
                    col.numbers.clear();
                    col.bytes.clear();
                }
                self.count = 0;
                return self.pool.push(bytes);
            }
        }
        let mut bytes = Vec::with_capacity(
            16 + self
                .columns
                .iter()
                .map(|col| col.bytes.len())
                .sum::<usize>(),
        );
        bytes.extend_from_slice(b"RFPC");
        bytes.seq(&[
            if self.address_v2 { 2 } else { 1 },
            self.count,
            self.fields.len(),
        ]);
        for col in &mut self.columns {
            col.write(&mut bytes, &mut 0);
            col.numbers.clear();
            col.bytes.clear();
        }
        self.count = 0;
        self.pool.push(bytes)
    }
}
pub struct Docs {
    ids: GzEncoder<BufWriter<File>>,
    compact_ids: bool,
    main: Store,
    sidecar: Option<Store>,
    extra_count: u32,
    extra_dir: Option<PathBuf>,
    boundary: Option<u32>,
    spatial: Option<spatial::Order>,
}
impl Docs {
    pub fn new(dir: &Path, config: &Value) -> Result<Self> {
        let main = Store::new(dir, config, false)?;
        let compact_ids = adaptive(config);
        let ids = GzEncoder::new(
            BufWriter::new(File::create(dir.join("docs/id-map.jsonl.gz"))?),
            if compact_ids {
                Compression::new(6)
            } else {
                Compression::fast()
            },
        );
        let boundary = config["osmDocs"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n > 0 && mixed(config));
        Ok(Self {
            ids,
            compact_ids,
            main,
            boundary,
            spatial: (config["spatialPagesV2"] == true && grouped(config))
                .then(|| spatial::Order::new(dir))
                .transpose()?,
            sidecar: None,
            extra_count: 0,
            extra_dir: mixed(config).then(|| dir.to_owned()),
        })
    }
    pub fn add(&mut self, doc: &Value, index: u32) -> Result<()> {
        if self.compact_ids {
            serde_json::to_writer(&mut self.ids, &doc["id"])?;
        } else {
            serde_json::to_writer(&mut self.ids, &(&doc["id"], index))?;
        }
        self.ids.write_all(b"\n")?;
        if self.boundary == Some(index) {
            if let Some(order) = &mut self.spatial {
                order.flush(&mut self.main)?;
            }
            self.main.start_civic(index)?;
        }
        let mut ordinal = None;
        if let Some(dir) = &self.extra_dir {
            if EXTRA_FIELDS.iter().any(|&field| !doc[field].is_null()) {
                let sidecar = match &mut self.sidecar {
                    Some(store) => store,
                    slot @ None => slot.insert(Store::new(dir, &Value::Null, true)?),
                };
                sidecar.add(doc, None)?;
                ordinal = Some(self.extra_count);
                self.extra_count += 1;
            }
        }
        if let Some(order) = &mut self.spatial {
            return order.push(doc, ordinal, &mut self.main);
        }
        self.main.add(doc, ordinal)
    }
    pub fn finish(mut self, dir: &Path, total: u32) -> Result<Value> {
        if let Some(order) = &mut self.spatial {
            order.flush(&mut self.main)?;
        }
        self.ids.finish()?.flush()?;
        let mut docs = self.main.finish(dir, total)?;
        if let Some(order) = self.spatial {
            order.finish(dir, &mut docs["pages"], total as usize)?;
        }
        if let Some(extras) = self.sidecar {
            let mut pages = extras.finish(dir, self.extra_count)?["pages"].take();
            pages["packs_path"] = json!("docs/extra-packs/");
            pages["total"] = json!(self.extra_count);
            docs["extras"] = pages;
        }
        Ok(docs)
    }
}

struct Store {
    pages: Option<Pages>,
    rows: Packs,
    pointers: BufWriter<File>,
    maxima: [usize; 4],
    extras: bool,
    count: usize,
}
impl Store {
    fn scratch(dir: &Path, extras: bool) -> PathBuf {
        dir.join(if extras {
            "_build/extra-pointers"
        } else {
            "_build/pointers"
        })
    }
    fn new(dir: &Path, config: &Value, extras: bool) -> Result<Self> {
        let pages = (extras || grouped(config))
            .then(|| Pages::new(config, extras))
            .transpose()?;
        let rows = Packs::new(dir.join(if extras {
            "docs/extra-packs"
        } else if pages.is_some() {
            "docs/page-packs"
        } else {
            "docs/packs"
        }))?
        .content_defined(config["contentDefinedPacks"] == true);
        let pointers = BufWriter::new(File::create(Self::scratch(dir, extras))?);
        Ok(Self {
            pages,
            rows,
            pointers,
            maxima: [0; 4],
            extras,
            count: 0,
        })
    }
    fn start_civic(&mut self, index: u32) -> Result<()> {
        let mut pages = self.pages.take().context("missing OSM segment")?;
        if let Some(batch) = pages.resolve()? {
            self.store_pages(batch)?;
        }
        if let Some(batch) = pages.flush()? {
            self.store_pages(batch)?;
        }
        pages.prefix = Some((index, pages.size));
        pages.cap = TAIL_SIZE;
        pages.sample = Some(Sample::civic());
        self.pages = Some(pages);
        Ok(())
    }
    fn add(&mut self, doc: &Value, extra: Option<u32>) -> Result<()> {
        if let Some(pages) = self.pages.as_mut() {
            if let Some(batch) = pages.add(doc, extra)? {
                self.store_pages(batch)?;
            }
            Ok(())
        } else {
            let ptr = self.rows.append_doc(&serde_json::to_vec(doc)?)?;
            self.pointer(ptr)
        }
    }
    fn store_pages(&mut self, batch: Batch) -> Result<()> {
        for (raw, bytes) in batch {
            let p = self.rows.append_compressed(&bytes, raw)?;
            self.pointer(p)?;
        }
        Ok(())
    }
    fn pointer(&mut self, p: Ptr) -> Result<()> {
        for (max, value) in self.maxima.iter_mut().zip([p.pack, p.start, p.len, p.raw]) {
            *max = (*max).max(value);
        }
        let mut raw = [0; 46];
        raw[..2].copy_from_slice(&u16::try_from(p.pack)?.to_le_bytes());
        for (i, v) in [p.start, p.len, p.raw].into_iter().enumerate() {
            raw[2 + 4 * i..6 + 4 * i].copy_from_slice(&u32::try_from(v)?.to_le_bytes());
        }
        raw[14..].copy_from_slice(&p.hash);
        self.pointers.write_all(&raw)?;
        self.count += 1;
        Ok(())
    }
    pub fn finish(mut self, dir: &Path, total: u32) -> Result<Value> {
        let mut pages = self.pages.take();
        if let Some(p) = pages.as_mut() {
            if let Some(batch) = p.resolve()? {
                self.store_pages(batch)?;
            }
        }
        let street_v3 = pages.as_ref().is_some_and(|p| p.street_v3);
        let address_v2 = pages.as_ref().is_some_and(|p| p.address_v2);
        let deltas = pages.as_ref().is_some_and(|p| p.deltas);
        let prefix = pages.as_ref().and_then(|p| p.prefix);
        let tail_size = pages.as_ref().map_or(1, |p| p.size);
        let page_size = prefix.map_or(tail_size, |(_, size)| size);
        let mut dictionary = None;
        let (fields, total, magic, folder, format, order) = if let Some(mut pages) = pages {
            if let Some(batch) = pages.flush()? {
                self.store_pages(batch)?;
            }
            while let Some(batch) = pages.pool.drain()? {
                self.store_pages(batch)?;
            }
            dictionary = pages.pool.dictionary();
            (
                Some(pages.fields),
                if let Some((boundary, size)) = prefix {
                    boundary.div_ceil(size as u32) + (total - boundary).div_ceil(tail_size as u32)
                } else {
                    total.div_ceil(page_size as u32)
                },
                b"RFPG",
                if self.extras {
                    "docs/extra-pages"
                } else {
                    "docs/pages"
                },
                "rfdocpageptr-v1",
                "doc-id-page",
            )
        } else {
            (
                None,
                total,
                b"RFPD",
                "docs/pointers",
                "rfdocptr-v1",
                "doc-id",
            )
        };
        anyhow::ensure!(total as usize == self.count, "page pointer count mismatch");
        let table = self.rows.finish()?;
        self.pointers.flush()?;
        drop(self.pointers);
        let mut header = magic.to_vec();
        // Keep the scratch format fixed and compact it during the existing
        // copy into the content-addressed table. Widths apply to the whole shard.
        let widths = self.maxima.map(|n| width(n) as usize);
        let stride = widths.iter().sum::<usize>() + 32;
        header.seq(&[1, total as usize]);
        header.seq(&widths);
        header.seq(&[32, stride]);
        let parent = dir.join(folder);
        fs::create_dir_all(&parent)?;
        let tmp = parent.join(".writing");
        let mut file = File::create(&tmp)?;
        file.write_all(&header)?;
        let path = Self::scratch(dir, self.extras);
        let mut input = File::open(&path)?;
        let mut sha = Sha256::new();
        sha.update(&header);
        let mut buf = vec![0u8; 46 * 16384];
        let mut compact = Vec::with_capacity(16384 * stride);
        let mut remaining = total as usize;
        while remaining > 0 {
            let count = remaining.min(buf.len() / 46);
            let rows = &mut buf[..count * 46];
            std::io::Read::read_exact(&mut input, rows)?;
            compact.clear();
            for row in rows.as_chunks::<46>().0 {
                for (offset, w) in [0, 2, 6, 10].into_iter().zip(widths) {
                    compact.extend_from_slice(&row[offset..offset + w]);
                }
                compact.extend_from_slice(&row[14..]);
            }
            file.write_all(&compact)?;
            sha.update(&compact);
            remaining -= count;
        }
        drop(input);
        fs::remove_file(path)?;
        file.flush()?;
        drop(file);
        let digest = hex::encode(sha.finalize());
        let name = format!("{folder}/0000.{}.bin.gz", &digest[..24]);
        fs::rename(tmp, dir.join(&name))?;
        let pointers = json!({"format":format,"version":1,"count":total,"checksum_bytes":32,"recordBytes":stride,
            "widths":{"pack":widths[0],"offset":widths[1],"length":widths[2],"logicalLength":widths[3]},
            "dataOffset":header.len(),"file":name,"order":order,"content_hash":digest,"immutable":true,
            "bytes":header.len()+total as usize*stride,"pack_table":table});
        let mut docs =
            json!({"storage":"range-pack-v1","compression":"gzip-member","packs":table.len()});
        if let Some(fields) = fields {
            docs["packs"] = json!(0);
            docs["pages"] = json!({
                "storage":"range-pack-v1","format":"rfdocpage-v1","encoding":"rfdocpagecols-v1","compression":"gzip-member",
                "fields":fields,"page_size":page_size,"max_overfetch_docs":16,"pointers":pointers,"packs":table.len()
            });
            if street_v3 {
                docs["pages"]["encoding"] = json!(STREET_ENCODING);
            } else if address_v2 {
                docs["pages"]["encoding"] = json!(ADDRESS_ENCODING);
            }
            if let Some(dict) = dictionary {
                docs["pages"]["compression"] = json!("gzip-or-zstd-v2");
                docs["pages"]["dictionary"] = json!(dict);
            }
            if deltas {
                docs["pages"]["numeric_deltas"] = json!(NUMERIC_DELTAS);
            }
            if let Some((start, size)) = prefix {
                docs["pages"]["segments"] = json!([
                    {"start":0,"page_start":0,"page_size":size},
                    {"start":start,"page_start":start.div_ceil(size as u32),"page_size":tail_size}
                ]);
            }
        } else {
            docs["pointers"] = pointers;
        }
        Ok(docs)
    }
}

#[derive(Default)]
struct Facet {
    lookup: FxHashMap<String, u32>,
    values: Vec<(String, u32)>,
    offsets: Vec<u32>,
    data: Vec<u8>,
    summary: Vec<u32>,
}
impl Facet {
    fn add(&mut self, v: &Value) -> Vec<u32> {
        self.offsets.push(self.data.len() as u32);
        let mut codes = vec![];
        for val in strings(v) {
            let code = if let Some(&code) = self.lookup.get(val) {
                code
            } else {
                let code = self.values.len() as u32 + 1;
                self.lookup.insert(val.into(), code);
                self.values.push((val.into(), 0));
                code
            };
            codes.push(code);
        }
        codes.sort_unstable();
        codes.dedup();
        self.data.var(codes.len());
        let mut prev = 0;
        for &code in &codes {
            self.data.var((code - prev) as usize);
            prev = code;
            self.values[code as usize - 1].1 += 1;
            let word = code as usize / 32;
            if word < 64 {
                if self.summary.len() <= word {
                    self.summary.resize(word + 1, 0);
                }
                self.summary[word] |= 1 << (code % 32);
            }
        }
        codes
    }
    fn words(&self) -> usize {
        self.values.len() / 32 + 1
    }
}
struct Chunk {
    ptr: Ptr,
    width: u8,
    range: Option<(f64, f64)>,
    words: Vec<u32>,
}
fn width(n: usize) -> u8 {
    if n <= 255 {
        1
    } else if n <= 65535 {
        2
    } else {
        4
    }
}
fn bitmap(out: &mut Vec<u8>, chunks: &[Chunk], present: impl Fn(&Chunk) -> bool) {
    for group in chunks.chunks(8) {
        let mut byte = 0;
        for (i, c) in group.iter().enumerate() {
            if present(c) {
                byte |= 1 << i;
            }
        }
        out.push(byte);
    }
}
pub struct Columns {
    facets: [Facet; 17],
    numbers: [Vec<f64>; 4],
    packs: Packs,
    chunks: [Vec<Chunk>; 21],
    start: usize,
    sorted: crate::sorted::NumericSort,
}
impl Columns {
    pub fn new(dir: &Path, scratch: &Path, content_defined: bool) -> Result<Self> {
        Ok(Self {
            sorted: crate::sorted::NumericSort::new(scratch)?,
            facets: Default::default(),
            numbers: Default::default(),
            packs: Packs::new(dir.join("doc-values/packs"))?.content_defined(content_defined),
            chunks: Default::default(),
            start: 0,
        })
    }
    pub fn add(
        &mut self,
        doc: &Value,
        index: u32,
        filters: &mut crate::filters::Filters,
    ) -> Result<()> {
        let mut codes = [None; 2];
        for (i, &key) in FACETS.iter().enumerate() {
            let values = self.facets[i].add(if i < 2 {
                &doc[key]
            } else {
                &doc["details"][key]
            });
            if i < 2 {
                codes[i] = match values.as_slice() {
                    [] => Some(0),
                    [code] => u16::try_from(*code).ok(),
                    _ => None,
                };
            } else {
                filters.detail(key, &values, index);
            }
        }
        filters.add(codes);
        for (i, &key) in NUMBER_KEYS.iter().enumerate() {
            let n = doc[key]
                .as_f64()
                .or_else(|| doc[key].as_str().and_then(|s| s.parse::<f64>().ok()))
                .filter(|n| n.is_finite())
                .unwrap_or(f64::NAN);
            let n = if i == 0 { n.round() } else { n };
            self.numbers[i].push(n);
            self.sorted.add(index, i, n)?;
        }
        if self.numbers[0].len() == CHUNK {
            self.flush()?;
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        let count = self.numbers[0].len();
        if count == 0 {
            return Ok(());
        }
        for (i, &key) in FACETS.iter().enumerate() {
            let f = &mut self.facets[i];
            let mut b = b"RFVB".to_vec();
            b.var(2);
            b.text(key);
            // Each row starts with its code count. Exactly one byte per row
            // means every count is zero. A dense zero mask avoids writing
            // thousands of increasing offsets. Keep populated rows sparse
            // because facet aggregation consumes their explicit code lists.
            let empty = f.data.len() == count;
            let w = if empty { 1 } else { width(f.data.len()) };
            b.extend([1, 1, w]);
            b.seq(&[
                if empty { 1 } else { f.words() },
                usize::from(!empty),
                self.start,
                count,
            ]);
            b.extend(0f64.to_le_bytes());
            if !empty {
                f.offsets.push(f.data.len() as u32);
                for n in &f.offsets {
                    b.extend(&n.to_le_bytes()[..w as usize]);
                }
            }
            f.offsets.clear();
            b.extend_from_slice(&f.data);
            f.data.clear();
            let ptr = self.packs.append(&b)?;
            self.chunks[i].push(Chunk {
                ptr,
                width: w,
                range: None,
                words: std::mem::take(&mut f.summary),
            });
        }
        for (i, &key) in NUMBERS.iter().enumerate() {
            let nums = &mut self.numbers[i];
            let min = nums.iter().copied().fold(f64::NAN, f64::min);
            let max = nums.iter().copied().fold(f64::NAN, f64::max);
            let int = i == 0 && (max - min < u32::MAX as f64 || min.is_nan());
            let w = if int {
                width((max - min) as usize + 1)
            } else {
                8
            };
            let mut b = b"RFVB".to_vec();
            b.var(2);
            b.text(key);
            b.extend([2, if int { 2 } else { 5 }, w]);
            b.seq(&[0, 0, self.start, count]);
            b.extend((if int && min.is_finite() { min } else { 0. }).to_le_bytes());
            for n in nums.drain(..) {
                if int {
                    b.extend(&((n - min + 1.) as u32).to_le_bytes()[..w as usize]);
                } else {
                    b.extend(n.to_le_bytes());
                }
            }
            let ptr = self.packs.append(&b)?;
            self.chunks[FACETS.len() + i].push(Chunk {
                ptr,
                width: w,
                range: min.is_finite().then_some((min, max)),
                words: vec![],
            });
        }
        self.start += count;
        Ok(())
    }
    pub fn type_codes_for(&self, names: &[String]) -> Vec<u16> {
        names
            .iter()
            .filter_map(|name| self.facets[1].lookup.get(name.as_str()).copied())
            .filter_map(|code| u16::try_from(code).ok())
            .collect()
    }
    pub fn finish(mut self, dir: &Path, manifest: &mut Value, v2_manifest: bool) -> Result<()> {
        self.flush()?;
        let packs = self.packs.finish()?;
        self.sorted.finish(dir, manifest)?;
        let mut bytes = b"RFVM".to_vec();
        if v2_manifest {
            bytes.seq(&[2, CHUNK, CHUNK, self.start]);
            for s in [
                "range-pack-v1",
                "gzip-member",
                "rfdocvalues-v1",
                "",
                "xxh3-64",
            ] {
                bytes.text(s);
            }
        } else {
            let mut checksums = Vec::new();
            for chunk in self.chunks.iter().flatten() {
                checksums.extend(chunk.ptr.hash);
            }
            let digest = hex::encode(Sha256::digest(&checksums));
            let rows = format!("doc-values/checksums.{}.bin", &digest[..24]);
            fs::write(dir.join(&rows), checksums)?;
            bytes.seq(&[1, CHUNK, CHUNK, self.start]);
            for s in [
                "range-pack-v1",
                "gzip-member",
                "rfdocvalues-v1",
                &rows,
                "sha256",
            ] {
                bytes.text(s);
            }
        }
        bytes.var(packs.len());
        for file in &packs {
            bytes.text(file);
        }
        bytes.var(self.chunks.len());
        for (i, &name) in FACETS.iter().chain(NUMBERS.iter()).enumerate() {
            bytes.text(name);
            let facet = i < FACETS.len();
            bytes.text(if facet { "facet" } else { "number" });
            bytes.text(if facet {
                "keyword"
            } else if name == "population" {
                "int"
            } else {
                "double"
            });
            let words = if facet { self.facets[i].words() } else { 0 };
            bytes.seq(&[words, 0]);
            let chunks = &self.chunks[i];
            bytes.var(chunks.len());
            let (mut pack, mut offset) = (0, 0);
            for c in chunks {
                bytes.zig(c.ptr.pack as i32 - pack);
                bytes.zig(c.ptr.start as i32 - offset);
                pack = c.ptr.pack as i32;
                offset = c.ptr.start as i32;
                bytes.var(c.ptr.len);
                bytes.push(c.width);
                if v2_manifest {
                    bytes.var(c.ptr.raw);
                    bytes.extend(c.ptr.xxh3.to_le_bytes());
                }
            }
            if !facet {
                bytes.push(1);
                bitmap(&mut bytes, chunks, |c| c.range.is_some());
                for (min, max) in chunks.iter().filter_map(|c| c.range) {
                    bytes.extend(min.to_le_bytes());
                    bytes.extend(max.to_le_bytes());
                }
            } else if words <= 64 {
                bytes.push(2);
                bytes.var(words);
                bitmap(&mut bytes, chunks, |_| true);
                for c in chunks {
                    for j in 0..words {
                        bytes.extend(c.words.get(j).copied().unwrap_or(0).to_le_bytes());
                    }
                }
            } else {
                bytes.push(0);
            }
        }
        let (file, _, _) = object(dir, "doc-values/manifest", &bytes)?;
        manifest["lazy_manifests"]["doc_values_v2"] = json!(file);
        if v2_manifest {
            manifest["features"]["docValueManifestV2"] = json!(true);
        }
        let mut dict = Directory::new(dir.join("facets"))?;
        let mut keys = FACETS;
        keys.sort_unstable();
        let mut fields = json!({});
        for key in keys {
            let f = &self.facets[FACETS.iter().position(|&x| x == key).unwrap()];
            let count = f.values.len() + 1;
            manifest["facets"][key] = json!({"count":count});
            fields[key] = json!({"count":count});
            let mut b = b"RFFD".to_vec();
            b.seq(&[1, count, 0, 0, 0]);
            for (v, n) in &f.values {
                b.text(v);
                b.text(v);
                b.var(*n as usize);
            }
            dict.insert(key, &b)?;
            if key == "type" {
                let types: Vec<Value> = f
                    .values
                    .iter()
                    .map(|(v, n)| json!({"value":v,"label":v,"n":n}))
                    .collect();
                fs::write(dir.join("_build/types.json"), serde_json::to_vec(&types)?)?;
            }
        }
        manifest["facet_dictionaries"] = json!({"format":"rffacets-v1","fields":fields,"directory":dict.finish()?,"packs":"facets/packs/"});
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_templates_preserve_exceptions_and_page_boundaries() -> Result<()> {
        let row = json!({"id":"way/42","title":"02-001B Rue Noël, Québec, QC, G1X, CA",
            "name":"02-001B Rue Noël, Québec, QC, G1X, CA","address":"02-001B Rue Noël, Québec, QC, G1X, CA",
            "house_number":"001B","unit":"02","street":"Rue Noël","city":"Québec","state":"QC",
            "postcode":"G1X","country":"CA","url":"https://www.openstreetmap.org/way/42"});
        assert!(civic_matches(&row, row["title"].as_str().unwrap()));
        assert!(!civic_matches(&row, "02-1B Rue Noël, Québec, QC, G1X, CA"));
        let mut col = Column::default();
        for (field, tag) in [("title", 10), ("name", 8), ("address", 8), ("url", 9)] {
            assert!(col.template(&row, field, true));
            assert_eq!(col.bytes.last(), Some(&tag));
        }
        let mut city = Column::default();
        for first in [true, false, true] {
            assert!(city.template(&row, "city", first));
        }
        let mut expected = vec![4];
        expected.text("Québec");
        let literal = expected.clone();
        expected.push(11);
        expected.extend(literal);
        assert_eq!(city.bytes, expected);
        let mut special = row;
        special["address"] = json!("Rue Noël 001B, unité 02");
        special["url"] = json!("https://example.com/way/42");
        assert!(!col.template(&special, "address", true));
        assert!(!col.template(&special, "url", true));
        Ok(())
    }

    #[test]
    fn numeric_wire_preserves_escapes_and_prediction() -> Result<()> {
        // A short final page can have a group followed by a partial group.
        let mut prefix = Column::default();
        let mut tail = Column::default();
        for value in [1e-7, -1e-7, -0.0, 1e-8] {
            prefix.add(&json!(value), "lat", true)?;
        }
        tail.add(&Value::Null, "lat", true)?;
        tail.add(&json!(0.0), "lat", true)?;
        tail.prepend(&prefix);
        let mut out = Vec::new();
        tail.write(&mut out, &mut 0);
        let mut expected = vec![7, 2, 7, 3, 3];
        expected.extend((-0.0_f64).to_le_bytes());
        expected.push(3);
        expected.extend(1e-8_f64.to_le_bytes());
        expected.extend([0, 7, 2]);
        assert_eq!(out, expected);

        let mut col = Column::default();
        for value in [i32::MIN, i32::MAX, i32::MIN + 1] {
            col.add(&json!(value), "population", true)?;
        }
        let mut out = Vec::new();
        col.write(&mut out, &mut 0);
        let mut expected = vec![7, 255, 255, 255, 255, 15, 3];
        expected.extend((i32::MAX as f64).to_le_bytes());
        expected.extend([7, 2]);
        assert_eq!(out, expected);
        Ok(())
    }

    #[test]
    fn civic_guard_uses_compressed_bytes() -> Result<()> {
        for (length, expected) in [(5, 32), (70, 24), (100, 16), (200, 8)] {
            let mut sample = Sample::civic();
            let mut seed = 1_u32;
            for _ in 0..CIVIC_GROUPS {
                let mut col = Column::default();
                for _ in 0..MIN_PAGE {
                    let text: String = (0..length)
                        .map(|_| {
                            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                            char::from(32 + ((seed >> 24) % 94) as u8)
                        })
                        .collect();
                    col.add(&json!(text), "address", true)?;
                }
                sample.groups.push(vec![col]);
            }
            assert_eq!(sample.size(), expected, "length {length}");
        }
        Ok(())
    }
}

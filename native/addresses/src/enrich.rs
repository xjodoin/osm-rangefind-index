use crate::{
    file_sha, fingerprint, hash, item, list, read_meta,
    records::{clean, lines, read_source, Record},
    safe_id, sync_dir, write_meta,
};
use anyhow::{ensure, Context, Result};
use flate2::{read::MultiGzDecoder, write::GzEncoder, Compression};
use rangefind::authority::normalize_address_authority_key as normalize;
use rustc_hash::FxHashSet;
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::{BufReader, Read, Write},
    path::Path,
};
use tempfile::NamedTempFile;

mod cache;
mod keys;
use keys::{key_hash, prefixed_hash, Streets};
mod postal;

fn join(parts: &[&str], sep: &str) -> String {
    let mut out = String::new();
    for part in parts.iter().filter(|s| !s.is_empty()) {
        if !out.is_empty() {
            out.push_str(sep)
        }
        out.push_str(part);
    }
    out
}

fn url(source: &Value) -> &str {
    let web = item(&source["website"]);
    if web.is_empty() {
        item(&source["url"])
    } else {
        web
    }
}
fn attribution(source: &Value) -> Value {
    let mut meta = json!({"source":source["name"]});
    for (key, attr) in [
        ("attribution", "attribution"),
        ("license", "license"),
        ("licenseUrl", "license_url"),
    ] {
        if !item(&source[key]).is_empty() {
            meta[attr] = source[key].clone()
        }
    }
    if !url(source).is_empty() {
        meta["url"] = json!(url(source))
    }
    meta
}

fn coordinate(x: f64) -> Value {
    // toFixed(7) rounds a decimal tie away from zero. The common case
    // needs no string conversion and whole coordinates serialize as integers.
    let scaled = x * 10_000_000.;
    let rounded = if scaled.fract().abs() == 0.5 {
        let residual = x.mul_add(10_000_000., -scaled);
        if x.signum() * residual < 0. {
            scaled.trunc()
        } else {
            scaled.round()
        }
    } else {
        scaled.round()
    };
    let value = rounded / 10_000_000.;
    if value.fract() == 0. {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn civic(s: &Value, r: &Record, key: &str) -> Result<String> {
    let id = if r.id.is_empty() {
        format!("{}/address/{}", item(&s["id"]), &hash(key)[..24])
    } else {
        format!("{}/{}", item(&s["id"]), r.id)
    };
    let include = s["includeUnits"] == true;
    let unit = if include { &r.unit } else { "" };
    let number = join(&[unit, &r.house_number], "-");
    let street = join(&[&number, &r.street], " ");
    let country = if s["includeCountry"] == false {
        ""
    } else {
        &r.country
    };
    let name = join(&[&street, &r.city, &r.state, &r.postcode, country], ", ");
    let link = if r.url.is_empty() { url(s) } else { &r.url };
    #[derive(serde::Serialize)]
    struct Civic<'a> {
        id: &'a str,
        url: &'a str,
        name: &'a str,
        address: &'a str,
        house_number: &'a str,
        street: &'a str,
        #[serde(skip_serializing_if = "str::is_empty")]
        unit: &'a str,
        #[serde(skip_serializing_if = "str::is_empty")]
        city: &'a str,
        #[serde(skip_serializing_if = "str::is_empty")]
        district: &'a str,
        #[serde(skip_serializing_if = "str::is_empty")]
        state: &'a str,
        #[serde(skip_serializing_if = "str::is_empty")]
        postcode: &'a str,
        #[serde(skip_serializing_if = "str::is_empty")]
        country: &'a str,
        source: &'a str,
        category: &'a str,
        #[serde(rename = "type")]
        kind: &'a str,
        lat: Value,
        lon: Value,
    }
    Ok(serde_json::to_string(&Civic {
        id: &id,
        url: link,
        name: &name,
        address: &name,
        house_number: &r.house_number,
        street: &r.street,
        unit,
        city: &r.city,
        district: &r.district,
        state: &r.state,
        postcode: &r.postcode,
        country: &r.country,
        source: item(&s["name"]),
        category: "address",
        kind: "civic_address",
        lat: coordinate(r.lat),
        lon: coordinate(r.lon),
    })?)
}

fn keys(number: &str, street: &str, city: &str, state: &str, country: &str) -> (String, String) {
    let loose = join(&[number, street, city], " ");
    let key = normalize(&join(&[&loose, state, country], " "));
    let loose = if city.is_empty() {
        String::new()
    } else {
        normalize(&loose)
    };
    (key, loose)
}

fn base_keys(doc: &Value) -> (String, String) {
    let get = |k: &str| doc[k].as_str().unwrap_or("");
    if get("house_number").is_empty() || get("street").is_empty() {
        (normalize(get("address")), String::new())
    } else {
        keys(
            get("house_number"),
            get("street"),
            get("city"),
            get("state"),
            get("country"),
        )
    }
}

fn opt_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    struct OptStr;
    impl<'de> serde::de::Visitor<'de> for OptStr {
        type Value = Option<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("any JSON value")
        }
        fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E> {
            Ok(Some(v.to_owned()))
        }
        fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E> {
            Ok(Some(v))
        }
        fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_some<D: serde::Deserializer<'de>>(
            self,
            d: D,
        ) -> std::result::Result<Self::Value, D::Error> {
            d.deserialize_any(self)
        }
        fn visit_bool<E>(self, _: bool) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_i64<E>(self, _: i64) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_u64<E>(self, _: u64) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_f64<E>(self, _: f64) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            while map
                .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                .is_some()
            {}
            Ok(None)
        }
    }
    deserializer.deserialize_any(OptStr)
}

#[derive(Default, serde::Deserialize)]
struct BaseDoc {
    #[serde(default, deserialize_with = "opt_string")]
    address: Option<String>,
    #[serde(default, deserialize_with = "opt_string")]
    house_number: Option<String>,
    #[serde(default, deserialize_with = "opt_string")]
    street: Option<String>,
    #[serde(default, deserialize_with = "opt_string")]
    city: Option<String>,
    #[serde(default, deserialize_with = "opt_string")]
    state: Option<String>,
    #[serde(default, deserialize_with = "opt_string")]
    country: Option<String>,
}

fn base_keys_doc(doc: &BaseDoc) -> (String, String) {
    let number = doc.house_number.as_deref().unwrap_or("");
    let street = doc.street.as_deref().unwrap_or("");
    if number.is_empty() || street.is_empty() {
        (
            normalize(doc.address.as_deref().unwrap_or("")),
            String::new(),
        )
    } else {
        keys(
            number,
            street,
            doc.city.as_deref().unwrap_or(""),
            doc.state.as_deref().unwrap_or(""),
            doc.country.as_deref().unwrap_or(""),
        )
    }
}

enum PartitionField {
    Country,
    State,
    City,
    District,
    Postcode,
    Id,
    Street,
    Unit,
    Kind,
    HouseNumber,
    Url,
}

enum PartitionFilter {
    AllowAll,
    DenyAll,
    Match {
        field: PartitionField,
        values: Vec<String>,
    },
}

impl PartitionFilter {
    fn new(source: &Value, region: &str) -> Self {
        let rule = &source["partition"];
        let filter = &rule["regions"][region];
        if filter.is_null() {
            return Self::AllowAll;
        }
        let field = match item(&rule["field"]) {
            "country" => PartitionField::Country,
            "state" => PartitionField::State,
            "city" => PartitionField::City,
            "district" => PartitionField::District,
            "postcode" => PartitionField::Postcode,
            "id" => PartitionField::Id,
            "street" => PartitionField::Street,
            "unit" => PartitionField::Unit,
            "kind" => PartitionField::Kind,
            "houseNumber" => PartitionField::HouseNumber,
            "url" => PartitionField::Url,
            _ => return Self::DenyAll,
        };
        let values = if filter.is_array() {
            list(filter)
                .iter()
                .map(|x| item(x).to_uppercase())
                .collect()
        } else {
            vec![item(filter).to_uppercase()]
        };
        Self::Match { field, values }
    }

    fn matches(&self, record: &Record) -> bool {
        match self {
            Self::AllowAll => true,
            Self::DenyAll => false,
            Self::Match { field, values } => {
                let value = match field {
                    PartitionField::Country => &record.country,
                    PartitionField::State => &record.state,
                    PartitionField::City => &record.city,
                    PartitionField::District => &record.district,
                    PartitionField::Postcode => &record.postcode,
                    PartitionField::Id => &record.id,
                    PartitionField::Street => &record.street,
                    PartitionField::Unit => &record.unit,
                    PartitionField::Kind => &record.kind,
                    PartitionField::HouseNumber => &record.house_number,
                    PartitionField::Url => &record.url,
                };
                values.iter().any(|target| {
                    if target.is_ascii() {
                        value.eq_ignore_ascii_case(target)
                    } else {
                        value.to_uppercase() == *target
                    }
                })
            }
        }
    }
}

// The launcher is normally exclusive. Guard this scratch directory as
// well for library callers, and reclaim temporary databases and gzip files
// left by an uncatchable kill without touching the previous output.
struct Scratch {
    dir: std::path::PathBuf,
    _lock: File,
}
impl Scratch {
    fn new(parent: &Path) -> Result<Self> {
        fs::create_dir_all(parent)?;
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(parent.join(".rf-address-enrichment.lock"))?;
        lock.try_lock()
            .context("Address enrichment already active in this directory")?;
        let dir = parent.join(".rf-address-enrichment.partial");
        if dir.exists() {
            fs::remove_dir_all(&dir)?
        }
        fs::create_dir(&dir)?;
        Ok(Self { dir, _lock: lock })
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

enum OutputMsg {
    Data(Vec<u8>),
    Commit,
}

struct Output<'a> {
    path: &'a Path,
    buf: Vec<u8>,
    tx: Option<std::sync::mpsc::SyncSender<OutputMsg>>,
    worker: Option<std::thread::JoinHandle<Result<u64>>>,
}
impl<'a> Output<'a> {
    fn new(path: &'a Path, level: u32, stage: &Scratch) -> Result<Self> {
        let file = NamedTempFile::new_in(&stage.dir)?;
        let dest = path.to_path_buf();
        let (tx, rx) = std::sync::mpsc::sync_channel::<OutputMsg>(8);
        let worker = std::thread::Builder::new()
            .name("rf-addr-gz".into())
            .spawn(move || -> Result<u64> {
                let mut enc = GzEncoder::new(file, Compression::new(level));
                let mut commit = false;
                while let Ok(msg) = rx.recv() {
                    match msg {
                        OutputMsg::Data(chunk) => enc.write_all(&chunk)?,
                        OutputMsg::Commit => {
                            commit = true;
                            break;
                        }
                    }
                }
                if !commit {
                    return Ok(0);
                }
                let file = enc.finish()?;
                file.as_file().sync_all()?;
                let len = file.as_file().metadata()?.len();
                file.persist(&dest)?;
                sync_dir(dest.parent().unwrap())?;
                Ok(len)
            })?;
        Ok(Self {
            path,
            buf: Vec::with_capacity(256 * 1024),
            tx: Some(tx),
            worker: Some(worker),
        })
    }
    fn line(&mut self, line: &str) -> Result<()> {
        self.buf.extend_from_slice(line.as_bytes());
        self.buf.push(b'\n');
        if self.buf.len() >= 256 * 1024 {
            let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(256 * 1024));
            if let Some(tx) = &self.tx {
                tx.send(OutputMsg::Data(chunk))
                    .map_err(|_| anyhow::anyhow!("address gzip writer failed"))?;
            }
        }
        Ok(())
    }
    fn commit(mut self) -> Result<u64> {
        let _ = self.path;
        if !self.buf.is_empty() {
            let chunk = std::mem::take(&mut self.buf);
            if let Some(tx) = &self.tx {
                tx.send(OutputMsg::Data(chunk))
                    .map_err(|_| anyhow::anyhow!("address gzip writer failed"))?;
            }
        }
        if let Some(tx) = self.tx.take() {
            tx.send(OutputMsg::Commit)
                .map_err(|_| anyhow::anyhow!("address gzip writer failed"))?;
        }
        self.worker
            .take()
            .expect("gzip worker")
            .join()
            .map_err(|_| anyhow::anyhow!("address gzip writer panicked"))?
    }
}
impl Write for Output<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= 256 * 1024 {
            let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(256 * 1024));
            if let Some(tx) = &self.tx {
                tx.send(OutputMsg::Data(chunk))
                    .map_err(|_| std::io::Error::other("address gzip writer failed"))?;
            }
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if !self.buf.is_empty() {
            let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(256 * 1024));
            if let Some(tx) = &self.tx {
                tx.send(OutputMsg::Data(chunk))
                    .map_err(|_| std::io::Error::other("address gzip writer failed"))?;
            }
        }
        Ok(())
    }
}
impl Drop for Output<'_> {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn osm_reader(input: &Path) -> Result<Box<dyn Read>> {
    let mut reader = BufReader::with_capacity(128 * 1024, File::open(input)?);
    use std::io::BufRead;
    if reader.fill_buf()?.starts_with(&[31, 139]) {
        Ok(Box::new(MultiGzDecoder::new(reader)))
    } else {
        Ok(Box::new(reader))
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Counts {
    rows_read: u64,
    normalized: u64,
    unique_civic: u64,
    addresses_written: u64,
    osm_duplicates: u64,
    source_duplicates: u64,
    invalid: u64,
    postal_samples: u64,
    postal_docs: u64,
}

fn copy_base(
    input: &Path,
    out: &mut Output,
    has_sources: bool,
    stop: crate::Control,
) -> Result<(u64, u64, FxHashSet<u128>)> {
    let mut osm_docs = 0u64;
    let mut osm_addresses = 0;
    let mut base = FxHashSet::default();
    lines(osm_reader(input)?, |line| {
        if osm_docs.is_multiple_of(4096) {
            crate::check(stop)?;
        }
        osm_docs += 1;
        out.line(line)?;
        if !has_sources {
            return Ok(());
        }
        let doc: BaseDoc = serde_json::from_str(line)?;
        let (full, loose) = base_keys_doc(&doc);
        if !full.is_empty() || !loose.is_empty() {
            osm_addresses += 1
        }
        if !full.is_empty() {
            base.insert(prefixed_hash(b"f\x1f", &full));
        }
        if !loose.is_empty() {
            base.insert(prefixed_hash(b"l\x1f", &loose));
        }
        Ok(())
    })?;
    Ok((osm_docs, osm_addresses, base))
}

fn full_pass(
    base: &FxHashSet<u128>,
    out: &mut Output,
    mut cache: Option<&mut Output>,
    sources: &[Value],
    region: &str,
    stop: crate::Control,
) -> Result<(Counts, Vec<Value>)> {
    let mut postal = postal::Postal::new(sources);
    let mut seen = FxHashSet::<u128>::default();
    let mut streets = Streets::default();
    let mut counts = Counts::default();
    let mut by_source = Vec::new();
    for (i, s) in sources.iter().enumerate() {
        let filter = PartitionFilter::new(s, region);
        let include_addresses = s["includeAddresses"] != false;
        let mut row_count = 0u64;
        let mut normalized = 0u64;
        let mut addresses = 0u64;
        read_source(s, |record| {
            if counts.rows_read.is_multiple_of(4096) {
                crate::check(stop)?;
            }
            counts.rows_read += 1;
            row_count += 1;
            let Some(r) = record.filter(|r| filter.matches(r)) else {
                counts.invalid += 1;
                return Ok(());
            };
            counts.normalized += 1;
            normalized += 1;
            if counts.normalized % 1_000_000 == 0 {
                eprintln!("{region}: {} address records normalized", counts.normalized)
            }
            if r.kind == "postal_code" {
                postal.add(i, &r, false);
                counts.postal_samples += 1;
                return Ok(());
            }
            let (key, loose) = streets.candidate(&r);
            if key.is_empty() || !seen.insert(key_hash(&key)) {
                counts.source_duplicates += 1;
                return Ok(());
            }
            counts.unique_civic += 1;
            if !r.postcode.is_empty() {
                postal.add(i, &r, true);
                counts.postal_samples += 1;
            }
            if !include_addresses {
                return Ok(());
            }
            let duplicate = base.contains(&prefixed_hash(b"f\x1f", &key))
                || (!loose.is_empty() && base.contains(&prefixed_hash(b"l\x1f", &loose)));
            if duplicate {
                counts.osm_duplicates += 1;
            }
            if !duplicate || cache.is_some() {
                let doc = civic(s, &r, &key)?;
                if let Some(cache) = cache.as_mut() {
                    write!(cache, "c{i}\tf\u{1f}{key}")?;
                    if !loose.is_empty() {
                        write!(cache, "\u{1e}l\u{1f}{loose}")?
                    }
                    cache.write_all(b"\t")?;
                    cache.line(&doc)?;
                }
                if !duplicate {
                    out.line(&doc)?;
                    counts.addresses_written += 1;
                    addresses += 1;
                }
            }
            Ok(())
        })?;
        by_source.push(
            json!({"id":s["id"],"rowsRead":row_count,"normalized":normalized,
            "invalid":row_count-normalized,"addressesWritten":addresses}),
        );
    }
    drop(seen);
    postal.documents(|doc| {
        if counts.postal_docs.is_multiple_of(4096) {
            crate::check(stop)?;
        }
        if let Some(cache) = cache.as_mut() {
            cache.write_all(b"p\t")?;
            cache.line(doc)?;
        }
        out.line(doc)?;
        counts.postal_docs += 1;
        Ok(())
    })?;
    Ok((counts, by_source))
}

/// Stream a plain or gzipped OSM JSONL input into an atomically published
/// gzipped corpus. No source candidate files become public artifacts.
pub fn enrich(input: &Path, output: &Path, region: &Value, prepared: &Value) -> Result<Value> {
    enrich_with_control(input, output, region, prepared, &|| false)
}

/// Cancel a long-running enrichment pass without replacing the last complete corpus.
pub fn enrich_with_control(
    input: &Path,
    output: &Path,
    region: &Value,
    prepared: &Value,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Value> {
    crate::check(stop)?;
    let rid = safe_id(item(&region["id"]))?;
    let descriptor = &prepared["regions"][rid];
    ensure!(
        descriptor["sources"].is_array() || prepared.is_null() || prepared == &json!({}),
        "Address sources for {rid} were not prepared"
    );
    let sources = list(&descriptor["sources"]);
    let parent = output.parent().context("Missing enrichment directory")?;
    let stage = Scratch::new(parent)?;
    let mut out = Output::new(output, 3, &stage)?;
    let (osm_docs, osm_addresses, base) = copy_base(input, &mut out, !sources.is_empty(), stop)?;
    let cache_enabled =
        !sources.is_empty() && std::env::var("ADDRESS_CANDIDATE_CACHE").as_deref() != Ok("0");
    let (counts, by_source, cache_status) = if cache_enabled {
        let path = parent.join("address-candidates.jsonl.gz");
        let meta_path = parent.join("address-candidates.jsonl.gz.meta.json");
        ensure!(
            output != path && input != path,
            "Candidate cache cannot be used as an OSM input or output"
        );
        let key = cache::key(sources, rid)?;
        let meta = read_meta(&meta_path)?;
        if cache::usable(&path, &meta, &key) {
            let (totals, by_source) = cache::replay(&path, &meta, &base, &mut out, sources, stop)?;
            (totals, by_source, "hit")
        } else {
            let mut cache = Output::new(&path, 1, &stage)?;
            let (totals, by_source) =
                full_pass(&base, &mut out, Some(&mut cache), sources, rid, stop)?;
            if meta_path.exists() {
                fs::remove_file(&meta_path)?;
            }
            let bytes = cache.commit()?;
            cache::save(&meta_path, &key, bytes, &totals, &by_source)?;
            (totals, by_source, "miss")
        }
    } else {
        let (totals, by_source) = full_pass(&base, &mut out, None, sources, rid, stop)?;
        (totals, by_source, "disabled")
    };
    crate::check(stop)?;
    let bytes = out.commit()?;
    let mut meta = serde_json::to_value(&counts)?;
    let total = osm_docs + counts.addresses_written + counts.postal_docs;
    meta["schemaVersion"] = json!(1);
    meta["osmDocs"] = json!(osm_docs);
    meta["osmAddresses"] = json!(osm_addresses);
    meta["docs"] = json!(total);
    meta["totalDocs"] = json!(total);
    meta["bytes"] = json!(bytes);
    meta["bySource"] = json!(by_source);
    meta["additionalSources"] = Value::Array(sources.iter().map(attribution).collect());
    meta["enrichmentIdentity"] = descriptor["identity"].clone();
    meta["candidateCache"] = json!(cache_status);
    Ok(meta)
}

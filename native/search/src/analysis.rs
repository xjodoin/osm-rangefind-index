use rangefind::analysis::default_analyzer;
use rangefind::authority::{
    authority_keys_for_value, suggest_key, AuthorityKeyKind, AuthorityKeyOptions,
    AuthorityNormalizer,
};
use rustc_hash::FxHashMap;
use serde_json::Value;
use std::borrow::Cow;

pub const FIELD_NAMES: [&str; 4] = ["title", "aliases", "address", "body"];
const PATHS: [&str; 4] = ["search_name", "aliases", "address_search", "body"];
const PARAMS: [(f64, f64); 4] = [(6., 0.4), (4., 0.5), (10., 0.2), (1., 0.75)];
pub fn strings(v: &Value) -> impl Iterator<Item = &str> {
    let slice = v
        .as_array()
        .map_or_else(|| std::slice::from_ref(v), Vec::as_slice);
    slice
        .iter()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
}

pub struct Terms {
    runs: [Vec<Vec<String>>; 4],
    pub lengths: [u64; 4],
}
impl Terms {
    pub fn new(doc: &Value) -> Self {
        // Civic rows use the address authority index alone.
        if PATHS.iter().all(|&path| doc[path].is_null()) {
            return Self {
                runs: Default::default(),
                lengths: [0; 4],
            };
        }
        let a = default_analyzer();
        let mut sample = String::new();
        for k in PATHS {
            if sample.len() >= 1600 && sample.encode_utf16().count() >= 1600 {
                break;
            }
            let mut used = 0;
            for part in strings(&doc[k]) {
                if used >= 800 {
                    break;
                }
                if !sample.is_empty() {
                    sample.push(' ')
                }
                for c in part.chars() {
                    used += c.len_utf16();
                    if used > 800 {
                        break;
                    }
                    sample.push(c);
                }
                used += 1;
            }
        }
        let lang = a.detect_language(&sample);
        let runs = std::array::from_fn(|i| {
            strings(&doc[PATHS[i]])
                .map(|text| {
                    let raw = if i == 3 && text.len() > 6000 {
                        // Rangefind's bodyIndexChars is a UTF-16 code-unit
                        // budget. Never split supplementary characters.
                        let mut units = 0;
                        let end = text
                            .char_indices()
                            .find_map(|(i, c)| {
                                units += c.len_utf16();
                                (units > 6000).then_some(i)
                            })
                            .unwrap_or(text.len());
                        &text[..end]
                    } else {
                        text
                    };
                    a.tokenize(raw, &lang, false)
                })
                .collect::<Vec<_>>()
        });
        let lengths = std::array::from_fn(|i| runs[i].iter().map(Vec::len).sum::<usize>() as u64);
        Self { runs, lengths }
    }
    pub fn scores(self, avg: [f64; 4]) -> FxHashMap<String, u32> {
        let mut primary = FxHashMap::default();
        let mut body = FxHashMap::default();
        for (i, parts) in self.runs.into_iter().enumerate() {
            let (weight, b) = PARAMS[i];
            let norm = 1. - b + b * (self.lengths[i] as f64 / avg[i].max(1.));
            let map = if i == 3 { &mut body } else { &mut primary };
            for run in parts {
                if i < 2 {
                    for n in [2, 3] {
                        for words in run.windows(n) {
                            *map.entry(words.join("_")).or_insert(0.) += 8.;
                        }
                    }
                }
                for term in run {
                    *map.entry(term).or_insert(0.) += weight / norm.max(0.2);
                }
            }
        }
        let mut rest: Vec<_> = body.into_iter().collect();
        if rest.len() > 12 {
            rest.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            rest.truncate(12);
        }
        for (k, v) in rest {
            let s = primary.entry(k).or_insert(0.);
            *s = s.max(v);
        }
        primary
            .into_iter()
            .map(|(k, v)| (k, (2200. * v / (1.2 + v)).round().max(1.) as u32))
            .collect()
    }
}
pub fn authority(doc: &Value) -> FxHashMap<String, u32> {
    let mut out = FxHashMap::<String, u32>::default();
    let mut add = |key, weight| {
        let score = out.entry(key).or_default();
        *score = (*score).max(weight);
    };
    for (path, weight) in [
        ("address", 4000000),
        ("interpolation_keys", 3000000),
        ("postal_lookup", 5000000),
        ("street_authority", 2000000),
    ] {
        let mut values: Vec<_> = strings(&doc[path]).map(Cow::Borrowed).collect();
        if path == "address" {
            let num = doc["house_number"].as_str().unwrap_or("").trim();
            let street = doc["street"].as_str().unwrap_or("").trim();
            if !num.is_empty() && !street.is_empty() {
                let base = format!("{num} {street}");
                if let Some(city) = ["city", "suburb", "district", "state"]
                    .iter()
                    .filter_map(|k| doc[k].as_str())
                    .map(str::trim)
                    .find(|s| !s.is_empty())
                {
                    values.push(Cow::Owned(format!("{base}, {city}")));
                }
                if let Some(post) = doc["postcode"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    values.push(Cow::Owned(format!("{base}, {post}")));
                }
                values.push(Cow::Owned(base));
            }
        }
        let opts = AuthorityKeyOptions {
            surface: path == "street_authority",
            exact: path == "street_authority" || path == "interpolation_keys",
            tokens: false,
            normalizer: Some(if path == "interpolation_keys" {
                AuthorityNormalizer::AddressRange
            } else {
                AuthorityNormalizer::Address
            }),
        };
        for s in values {
            for it in authority_keys_for_value(&s, &opts, &|_| vec![]) {
                let score = match it.kind {
                    AuthorityKeyKind::Surface => weight * 2,
                    AuthorityKeyKind::Exact => weight,
                    _ => weight * 8 / 10,
                };
                add(it.key, score);
            }
        }
    }
    let weight = doc["population"].as_f64().unwrap_or(0.) as u32;
    for path in ["search_name", "aliases"] {
        for raw in strings(&doc[path]) {
            // The two parts of an autocomplete key are NUL-separated.
            let display = raw
                .split(|c: char| c.is_whitespace() || c == '\0')
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let key = suggest_key(&display);
            for pos in std::iter::once(0)
                .chain(key.match_indices(' ').map(|(i, _)| i + 1))
                .take(4)
            {
                let partial = &key[pos..];
                if !partial.is_empty() {
                    add(format!("s|{partial}\0{display}"), weight);
                }
            }
        }
    }
    out
}

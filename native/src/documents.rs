use crate::{
    geometry::{polyline, Point},
    tags::*,
};
use rangefind::{
    authority::address::{
        interpolate_address_range_point, normalize_address_key, normalize_postal_code_spacing,
    },
    util::fold::fold_multi,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
pub type Tags = HashMap<String, String>;

pub fn clean(text: &str) -> String {
    let mut last = false;
    text.chars()
        .filter_map(|c| {
            let special = matches!(c, '\0'..='\u{1f}' | '\u{85}' | '\u{2028}' | '\u{2029}');
            let skip = special && last;
            last = special;
            if skip {
                None
            } else if special {
                Some(' ')
            } else {
                Some(c)
            }
        })
        .collect::<String>()
        .trim()
        .to_string()
}
pub fn identity(text: &str) -> String {
    fold_multi(text, true)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}
fn field<'a>(tags: &'a Tags, key: &str) -> &'a str {
    tags.get(key).map(String::as_str).unwrap_or("")
}
fn category(tags: &Tags) -> Option<(&str, &str)> {
    if field(tags, "place") == "locality" && field(tags, "aeroway") == "aerodrome" {
        return Some(("aeroway", "aerodrome"));
    }
    CATEGORY_KEYS.iter().find_map(|&key| {
        let v = field(tags, key);
        (!v.is_empty() && !NOISE_TYPES.contains(&v)).then_some((key, v))
    })
}
pub fn searchable(tags: &Tags) -> bool {
    tags.contains_key("name")
        || tags.contains_key("addr:full")
        || tags.contains_key("addr:interpolation")
        || (tags.contains_key("addr:housenumber")
            && (tags.contains_key("addr:street") || tags.contains_key("addr:place")))
        || category(tags).is_some()
}
pub fn retain_geometry(tags: &Tags, refs: &[i64]) -> bool {
    if !(4..=2048).contains(&refs.len()) || refs.first() != refs.last() {
        return false;
    }
    category(tags).is_some()
        || ((tags.contains_key("building") || field(tags, "area") == "yes")
            && tags.contains_key("name"))
}
fn priority(table: &[(&str, u8)], key: &str) -> Option<u8> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}
fn language(s: &str) -> bool {
    let mut chunks = s.split('-');
    let lang = chunks.next().unwrap_or("");
    (2..=3).contains(&lang.len())
        && lang.bytes().all(|c| c.is_ascii_alphabetic())
        && chunks
            .all(|x| (2..=8).contains(&x.len()) && x.bytes().all(|c| c.is_ascii_alphanumeric()))
}
fn alias(key: &str) -> Option<(u8, Option<u8>)> {
    if let Some(p) = priority(ALIAS_KEY_PRIORITY, key) {
        return Some((p, priority(FALLBACK_NAME_PRIORITY, key)));
    }
    if let Some((base, lang)) = key.rsplit_once(':') {
        if language(lang) {
            if let Some(p) = priority(ALIAS_KEY_PRIORITY, base) {
                return Some((
                    p + 1,
                    Some(priority(FALLBACK_NAME_PRIORITY, base).unwrap_or(100) + 1),
                ));
            }
        }
    }
    let suffix = key.strip_prefix("name:")?;
    if suffix.is_empty()
        || matches!(
            suffix.split(':').next()?.to_ascii_lowercase().as_str(),
            "etymology"
                | "language"
                | "pronunciation"
                | "signed"
                | "source"
                | "prefix"
                | "suffix"
                | "conditional"
        )
    {
        return None;
    }
    if language(suffix) {
        Some((25, Some(25)))
    } else if suffix.len() >= 4 && suffix.as_bytes()[..4].iter().all(u8::is_ascii_digit) {
        Some((91, None))
    } else {
        Some((85, None))
    }
}
fn names(tags: &Tags) -> (String, Vec<String>) {
    let mut all = Vec::new();
    for (key, raw) in tags {
        if let Some((rank, fallback)) = alias(key) {
            for (i, v) in raw.split(';').enumerate() {
                let text = clean(v);
                if !text.is_empty() {
                    all.push((rank, key, i, text, fallback))
                }
            }
        }
    }
    all.sort_unstable();
    let mut name = clean(field(tags, "name"));
    if name.is_empty() {
        if let Some((_, _, _, text, _)) = all
            .iter()
            .filter(|v| v.4.is_some())
            .min_by_key(|v| (v.4, v.1, v.2))
        {
            name = text.clone()
        }
    }
    let mut seen = HashSet::from([identity(&name), String::new()]);
    // Major localities often have more than 24 translations. Keep the
    // existing priority order and a small cap on ordinary POIs.
    let limit = if tags.contains_key("place") || field(tags, "boundary") == "administrative" {
        96
    } else {
        24
    };
    let aliases = all
        .into_iter()
        .map(|v| v.3)
        .filter(|s| seen.insert(identity(s)))
        .take(limit)
        .collect();
    (name, aliases)
}
fn uniq<'a>(parts: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    parts
        .into_iter()
        .filter(|v| !v.is_empty() && seen.insert(v.to_lowercase()))
        .collect()
}
fn address(tags: &Tags) -> (Value, bool) {
    let mut a = json!({});
    if !ADDRESS_TAG_KEYS.iter().any(|k| tags.contains_key(*k)) {
        return (a, false);
    }
    for (key, keys) in [
        ("house_number", &["housenumber"][..]),
        ("street", &["street", "place"]),
        ("unit", &["unit", "flats"]),
        ("suburb", &["suburb"]),
        ("city", &["city", "town", "village", "hamlet"]),
        ("district", &["district", "county"]),
        ("state", &["state", "province"]),
        ("postcode", &["postcode"]),
        ("country", &["country"]),
    ] {
        if let Some(s) = keys
            .iter()
            .filter_map(|k| tags.get(&format!("addr:{k}")))
            .find(|s| !s.is_empty())
        {
            let mut s = clean(s);
            if key == "postcode" {
                s = normalize_postal_code_spacing(&s);
            }
            if !s.is_empty() {
                a[key] = json!(s);
            }
        }
    }
    let get = |k: &str| a[k].as_str().unwrap_or("");
    let mut base = uniq([get("house_number"), get("street")]).join(" ");
    if !base.is_empty() && !get("unit").is_empty() {
        base.push_str(&format!(", Unit {}", get("unit")));
    }
    let mut formatted = clean(field(tags, "addr:full"));
    let complete =
        !formatted.is_empty() || (!get("house_number").is_empty() && !get("street").is_empty());
    if formatted.is_empty() {
        formatted = uniq([
            base.as_str(),
            get("suburb"),
            get("city"),
            get("district"),
            get("state"),
            get("postcode"),
            get("country"),
        ])
        .join(", ");
    }
    if !formatted.is_empty() {
        a["address"] = json!(formatted);
        a["address_search"] = json!(formatted);
    } else {
        a = json!({})
    }
    (a, complete)
}
fn label(s: &str) -> String {
    s.split(['_', ';'])
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}
fn numeric(s: &str) -> f64 {
    s.trim()
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .unwrap_or(0.)
}
pub fn round7(n: f64) -> f64 {
    (n * 1e7).round() / 1e7
}
pub fn document(kind: &str, id: i64, point: Point, tags: &Tags) -> Option<Value> {
    let (name, aliases) = names(tags);
    let (cat, ty) = category(tags)
        .or_else(|| {
            (!name.is_empty() && tags.contains_key("highway"))
                .then(|| ("highway", field(tags, "highway")))
        })
        .unwrap_or(("", ""));
    let (addr, complete) = address(tags);
    if name.is_empty() && cat.is_empty() && !complete {
        return None;
    }
    let (cat, ty) = if cat.is_empty() && addr["address"].is_string() {
        ("address", "address")
    } else {
        (cat, ty)
    };
    let title = label(ty);
    let name = if name.is_empty() {
        addr["address"].as_str().unwrap_or(&title).to_owned()
    } else {
        name
    };
    let mut details = json!({});
    for &(key, keys) in DETAILS {
        if let Some(v) = keys
            .iter()
            .filter_map(|k| tags.get(*k))
            .map(|s| clean(s))
            .find(|v| !v.is_empty())
        {
            details[key] = json!(v)
        }
    }
    let body = [
        title.as_str(),
        cat,
        &label(field(tags, "cuisine")),
        details["brand"].as_str().unwrap_or(""),
        details["operator"].as_str().unwrap_or(""),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    let population = numeric(field(tags, "population"));
    let mut score = if cat == "place" {
        PLACE_PROMINENCE
            .iter()
            .find(|(k, _)| *k == ty)
            .map(|p| p.1)
            .unwrap_or(0.08)
    } else {
        0.05
    };
    score = score
        .max(numeric(field(tags, "importance")))
        .max(((population.max(0.) + 1.).log10() / 7.4).min(0.96));
    score += match field(tags, "capital").trim().to_ascii_lowercase().as_str() {
        "" | "no" => 0.,
        "yes" => 0.12,
        _ => 0.08,
    };
    for (cond, n) in [
        (tags.contains_key("wikipedia"), 0.08),
        (tags.contains_key("wikidata"), 0.05),
        (
            tags.contains_key("website") || tags.contains_key("contact:website"),
            0.025,
        ),
        (
            tags.contains_key("brand") || tags.contains_key("operator"),
            0.025,
        ),
    ] {
        if cond {
            score += n
        }
    }
    let lat = round7(point.0);
    let lon = round7(point.1);
    let mut d = json!({"id":format!("{kind}/{id}"),"url":format!("https://www.openstreetmap.org/{kind}/{id}"),"name":name,"search_name":name,"body":body,"lat":lat,"lon":lon,"geo_lat":lat,"geo_lon":lon,"prominence":(score.min(1.)*1e6).round()/1e6});
    if !details.as_object()?.is_empty() {
        d["details"] = details;
    }
    if !aliases.is_empty() {
        d["aliases"] = json!(aliases)
    }
    d.as_object_mut()?.extend(addr.as_object()?.clone());
    if !cat.is_empty() {
        d["category"] = json!(cat);
        d["type"] = json!(ty);
    }
    if cat == "highway" {
        if d["street"].is_null() {
            d["street"] = json!(name);
        }
        if let Some(city) = d["city"].as_str() {
            d["street_authority"] = json!(format!("{name}, {city}"));
        }
    }
    if tags.contains_key("place") && population > 0. {
        d["population"] = json!(population);
    }
    Some(d)
}

fn base36(mut n: u64) -> String {
    let mut result = Vec::new();
    loop {
        result.push(char::from_digit((n % 36) as u32, 36).unwrap());
        n /= 36;
        if n == 0 {
            break;
        }
    }
    result.into_iter().rev().collect()
}
pub fn ranges(
    id: i64,
    refs: &[i64],
    points: &[Option<Point>],
    tags: &Tags,
    addresses: &rustc_hash::FxHashMap<i64, Tags>,
) -> Vec<Value> {
    let kind = field(tags, "addr:interpolation").to_lowercase();
    let step = match kind.as_str() {
        "even" | "odd" => 2,
        "all" => 1,
        _ => kind.parse::<u64>().unwrap_or_default(),
    };
    if step == 0 {
        return vec![];
    }
    let anchors: Vec<_> = refs
        .iter()
        .enumerate()
        .filter_map(|(i, k)| {
            let t = addresses.get(k)?;
            Some((i, field(t, "addr:housenumber").parse::<u64>().ok()?, t))
        })
        .collect();
    if anchors.len() < 2 || anchors[0].0 != 0 || anchors.last().unwrap().0 + 1 != points.len() {
        return vec![];
    }
    let mut out = vec![];
    'pair: for a in anchors.windows(2) {
        let [(i, start, l), (j, end, r)] = [a[0], a[1]];
        let span = start.abs_diff(end);
        if span <= step
            || span % step != 0
            || span > 1_000_000
            || (kind == "even" && start % 2 == 1)
            || (kind == "odd" && start % 2 == 0)
        {
            continue;
        }
        let mut merged = Tags::new();
        for &k in ADDRESS_TAG_KEYS {
            if matches!(
                k,
                "addr:housenumber" | "addr:unit" | "addr:flats" | "addr:full"
            ) {
                continue;
            }
            if l.contains_key(k)
                && r.contains_key(k)
                && normalize_address_key(field(l, k)) != normalize_address_key(field(r, k))
            {
                continue 'pair;
            }
            if let Some(v) = tags.get(k).or_else(|| l.get(k)).or_else(|| r.get(k)) {
                merged.insert(k.to_string(), v.clone());
            }
        }
        let (addr, _) = address(&merged);
        let get = |k: &str| addr[k].as_str().unwrap_or("");
        let street = get("street");
        if street.is_empty() {
            continue;
        }
        let Some(coords) = points[i..=j].iter().copied().collect::<Option<Vec<_>>>() else {
            continue;
        };
        let geometry = polyline(&coords, 1e6);
        let Ok(Some(p)) = interpolate_address_range_point(
            &geometry,
            start as f64,
            end as f64,
            (start as f64 + end as f64) / 2.,
        ) else {
            continue;
        };
        let lat = round7(p.lat);
        let lon = round7(p.lon);
        let locality = uniq([
            get("suburb"),
            get("city"),
            get("district"),
            get("state"),
            get("country"),
        ]);
        let label = format!("{start}–{end} {street}");
        let name = uniq([
            &label,
            get("suburb"),
            get("city"),
            get("district"),
            get("state"),
            get("postcode"),
            get("country"),
        ])
        .join(", ");
        let mut tails = vec![];
        for n in 0..=locality.len() {
            tails.push(
                uniq(std::iter::once(street).chain(locality.iter().take(n).copied())).join(" "),
            );
        }
        if !get("postcode").is_empty() {
            tails.push(format!("{street} {}", get("postcode")));
            tails.push(format!(
                "{street} {} {}",
                locality.join(" "),
                get("postcode")
            ));
        }
        for t in &mut tails {
            let normalized = normalize_address_key(t);
            let mut words: Vec<_> = normalized.split_whitespace().collect();
            words.sort_unstable();
            *t = words.join(" ");
        }
        let mut keys = vec![];
        let tails = uniq(tails.iter().map(String::as_str));
        for bucket in start.min(end) / 16..=start.max(end) / 16 {
            for parity in 0..=1 {
                if step % 2 == 0 && parity != start % 2 {
                    continue;
                }
                for t in &tails {
                    keys.push(format!("{t} {} {parity}", base36(bucket)));
                }
            }
        }
        let mut doc = json!({"id":format!("way/{id}/address-range/{}",out.len()),"url":format!("https://www.openstreetmap.org/way/{id}"),"name":name,"search_name":name,"address_search":name,"body":format!("address interpolation {kind}"),"category":"address","type":"interpolated_address_range","lat":lat,"lon":lon,"geo_lat":lat,"geo_lon":lon,"interpolation_keys":keys,"_address_range_start":start,"_address_range_end":end,"_address_range_step":step,"_address_range_geometry":geometry,"_address_range_kind":kind,"_address_range_inclusion":tags.get("addr:inclusion").map(String::as_str).unwrap_or("actual")});
        for k in [
            "street", "suburb", "city", "district", "state", "postcode", "country",
        ] {
            if addr[k].is_string() {
                doc[k] = addr[k].clone()
            }
        }
        out.push(doc)
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translations_beyond_first_24_remain_searchable_for_places() {
        let mut tags = Tags::from([
            ("name".into(), "München".into()),
            ("name:zh-Hant".into(), "慕尼黑".into()),
            ("name:pronunciation".into(), "ignored".into()),
        ]);
        for (i, lang) in
            "ar az be bg bn ca cs cy da de el en eo es et eu fa fi fr gl he hi hr hu id it ja ko ms"
                .split_whitespace()
                .enumerate()
        {
            tags.insert(format!("name:{lang}"), format!("translation {i}"));
        }
        assert_eq!(names(&tags).1.len(), 24);
        tags.insert("place".into(), "city".into());
        let (name, aliases) = names(&tags);
        assert_eq!(name, "München");
        assert_eq!(aliases.len(), 30);
        assert!(aliases.iter().any(|a| a == "慕尼黑"));
        assert!(!aliases.iter().any(|a| a == "ignored"));
    }
}

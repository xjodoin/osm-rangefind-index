//! Normalize the subset of OSM attributes needed for routing before retaining
//! ways. The class ordering is part of the on-disk time-bucket contract.
use regex::Regex;
use std::{collections::HashMap, hash::Hash, sync::LazyLock};
pub(crate) type Tags<'a> = HashMap<&'a str, &'a str>;
pub(crate) fn get<'a>(t: &Tags<'a>, key: &str) -> &'a str {
    t.get(key).copied().unwrap_or_default()
}
fn first<'a>(t: &Tags<'a>, keys: &[&str]) -> &'a str {
    keys.iter()
        .find_map(|k| t.get(k).copied())
        .unwrap_or_default()
}

const CAR: &[(&str, u8)] = &[
    ("motorway", 105),
    ("motorway_link", 55),
    ("trunk", 85),
    ("trunk_link", 45),
    ("primary", 65),
    ("primary_link", 40),
    ("secondary", 55),
    ("secondary_link", 35),
    ("tertiary", 45),
    ("tertiary_link", 30),
    ("unclassified", 40),
    ("residential", 30),
    ("living_street", 10),
    ("service", 15),
    ("road", 30),
    ("ferry", 20),
    ("shuttle_train", 60),
];
const BIKE: &[(&str, u8)] = &[
    ("cycleway", 18),
    ("living_street", 14),
    ("residential", 15),
    ("unclassified", 15),
    ("tertiary", 15),
    ("tertiary_link", 15),
    ("secondary", 13),
    ("secondary_link", 13),
    ("primary", 10),
    ("primary_link", 10),
    ("service", 12),
    ("track", 11),
    ("path", 12),
    ("footway", 6),
    ("pedestrian", 6),
    ("road", 14),
    ("ferry", 20),
    ("shuttle_train", 60),
];
const FOOT: &[(&str, u8)] = &[
    ("footway", 5),
    ("path", 5),
    ("pedestrian", 5),
    ("steps", 3),
    ("living_street", 5),
    ("residential", 5),
    ("service", 5),
    ("track", 5),
    ("unclassified", 5),
    ("tertiary", 5),
    ("tertiary_link", 5),
    ("secondary", 5),
    ("secondary_link", 5),
    ("primary", 4),
    ("primary_link", 4),
    ("cycleway", 5),
    ("road", 5),
    ("ferry", 20),
    ("shuttle_train", 60),
];
pub(crate) fn classes(mode: &str) -> &'static [(&'static str, u8)] {
    match mode {
        "car" => CAR,
        "bike" => BIKE,
        _ => FOOT,
    }
}
fn denied(v: &str) -> bool {
    matches!(
        v,
        "no" | "private" | "delivery" | "agricultural" | "forestry" | "military"
    )
}
fn access<'a>(t: &Tags<'a>, mode: &str) -> &'a str {
    first(
        t,
        match mode {
            "car" => &["motorcar", "motor_vehicle", "vehicle", "access"],
            "bike" => &["bicycle", "vehicle", "access"],
            _ => &["foot", "access"],
        },
    )
}
pub(crate) fn blocked(t: &Tags, mode: &str) -> bool {
    let b = get(t, "barrier");
    if b.is_empty() {
        return false;
    }
    let rule = access(t, mode);
    if !rule.is_empty() {
        return denied(rule);
    }
    if get(t, "locked") == "yes"
        || matches!(
            b,
            "wall"
                | "fence"
                | "hedge"
                | "ditch"
                | "jersey_barrier"
                | "debris"
                | "yes"
                | "guard_rail"
        )
    {
        return true;
    }
    if mode == "foot" {
        return false;
    }
    matches!(
        b,
        "stile" | "kissing_gate" | "turnstile" | "full-height_turnstile" | "wicket_gate"
    ) || mode == "car"
        && matches!(
            b,
            "bollard"
                | "block"
                | "planter"
                | "cycle_barrier"
                | "motorcycle_barrier"
                | "sump_buster"
                | "hampshire_gate"
        )
}

pub(crate) fn junction(t: &Tags, mode: &str) -> ([u8; 2], [u8; 2]) {
    let highway = get(t, "highway");
    let crossing = get(t, "crossing");
    let kind = match highway {
        "traffic_signals" => 1,
        "stop" => 2,
        "give_way" => 3,
        "mini_roundabout" => 6,
        "crossing" if crossing == "traffic_signals" => 1,
        "crossing"
            if matches!(crossing, "marked" | "zebra" | "uncontrolled")
                || !matches!(get(t, "crossing:markings"), "" | "no") =>
        {
            5
        }
        "crossing" => 0,
        "level_crossing" => 4,
        _ if get(t, "railway") == "level_crossing" => 4,
        _ => 0,
    };
    let index = if kind == 1 && highway == "crossing" {
        7
    } else {
        kind as usize
    };
    let table = match mode {
        "car" => [0, 100, 20, 10, 60, 0, 25, 50],
        "bike" => [0, 80, 15, 5, 40, 0, 15, 40],
        _ => [0, 60, 0, 0, 30, 0, 0, 20],
    };
    // A stop sign can share a node with a railway crossing. A pedestrian
    // pays the train delay even though the stop sign has no walking cost.
    let penalty =
        if table[index] == 0 && highway != "crossing" && get(t, "railway") == "level_crossing" {
            table[4]
        } else {
            table[index]
        };
    match get(t, "direction") {
        "forward" => ([kind, 0], [penalty, 0]),
        "backward" => ([0, kind], [0, penalty]),
        _ => ([kind; 2], [penalty; 2]),
    }
}

#[derive(Default)]
pub(crate) struct Table<T> {
    pub list: Vec<T>,
    index: HashMap<T, u32>,
}
impl<T: Default + Clone + Eq + Hash> Table<T> {
    pub fn id(&mut self, value: T) -> u32 {
        if value == T::default() {
            return 0;
        }
        *self.index.entry(value.clone()).or_insert_with(|| {
            self.list.push(value);
            self.list.len() as u32
        })
    }
}
pub(crate) type Limit = [u32; 4]; // height cm, weight kg, width cm, length cm
pub(crate) type Window = [u32; 5]; // days, start/end minute, start/end month
pub(crate) type Sign = [String; 5]; // ref, exit, destination ref, destination, network
#[derive(Default)]
pub(crate) struct Tables {
    pub names: Table<String>,
    pub signs: Table<Sign>,
    pub limits: Table<Limit>,
    pub turns: Table<Window>,
    pub speeds: Table<[u32; 6]>,
    pub tolls: Table<(u32, String)>,
    pub panels: Table<String>,
    pub lanes: Table<Vec<u8>>,
}
#[derive(Clone, Copy, Default)]
pub(crate) struct Road {
    pub class: u8,
    pub one: i8,
    pub centre: bool,
    pub flags: u8,
    pub speed: [f64; 2],
    pub posted: [u8; 2],
    pub cond: u32,
    pub name: u32,
    pub sign: [u32; 2],
    pub limit: u32,
    pub toll: u32,
    pub lane: [u32; 2],
    pub panel: [u32; 2],
    pub wait: u16,
    pub duration: u32,
}
fn speed(s: &str) -> f64 {
    match s.trim() {
        "none" => 120.,
        "walk" => 8.,
        s => {
            let val = number(s);
            if s.to_ascii_lowercase().contains("mph") {
                val * 1.609344
            } else {
                val
            }
        }
    }
}
fn number(s: &str) -> f64 {
    s.trim()
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .next()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(0.)
}
fn length(s: &str) -> u32 {
    if s.is_empty() {
        return 0;
    }
    static IMPERIAL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^([0-9]+(?:\.[0-9]+)?)\s*(?:'|ft|feet)\s*(?:([0-9]+(?:\.[0-9]+)?)\s*(?:"|in|inch(?:es)?)?)?$"#).unwrap()
    });
    static METRIC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([0-9]+(?:\.[0-9]+)?)\s*(m|metre|meter|metres|meters)?$").unwrap()
    });
    let value = s.trim().replace(',', ".").to_ascii_lowercase();
    if let Some(m) = IMPERIAL.captures(&value) {
        return ((number(&m[1]) * 12. + m.get(2).map(|v| number(v.as_str())).unwrap_or_default())
            * 2.54)
            .round() as u32;
    }
    if let Some(m) = METRIC.captures(&value) {
        return (number(&m[1]) * 100.).round() as u32;
    }
    0
}
fn weight(s: &str) -> u32 {
    if s.is_empty() {
        return 0;
    }
    static WEIGHT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([0-9]+(?:\.[0-9]+)?)\s*(t|to?nnes?|kg|lbs?|st)?$").unwrap()
    });
    let value = s.trim().replace(',', ".").to_ascii_lowercase();
    let Some(v) = WEIGHT.captures(&value) else {
        return 0;
    };
    let kg = match v.get(2).map(|v| v.as_str()) {
        Some("kg") => 1.,
        Some("lb" | "lbs") => 0.45359237,
        Some("st") => 907.18474,
        _ => 1000.,
    };
    (number(&v[1]) * kg).round() as u32
}
fn charge(s: &str) -> Option<(u32, String)> {
    static PRICE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([0-9]+(?:[.,][0-9]+)?)\s*([A-Za-z]{3})?$").unwrap());
    let m = PRICE.captures(s.trim())?;
    let cents = (number(&m[1].replace(',', ".")) * 100.).round() as u32;
    let currency = m
        .get(2)
        .map(|s| s.as_str().to_ascii_uppercase())
        .unwrap_or_default();
    (cents > 0).then_some((cents, currency))
}
fn measurement(tags: &Tags, keys: &[&str], parse: fn(&str) -> u32) -> u32 {
    keys.iter()
        .filter_map(|key| tags.get(key))
        .map(|s| parse(s))
        .find(|&v| v > 0)
        .unwrap_or_default()
}
pub(crate) fn clean(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
fn duration(s: &str) -> u32 {
    if s.starts_with('P') {
        let mut seconds = 0.;
        let mut v = String::new();
        for c in s.chars() {
            if c.is_ascii_digit() || c == '.' {
                v.push(c);
                continue;
            }
            seconds += number(&v)
                * match c {
                    'D' => 86400.,
                    'H' => 3600.,
                    'M' => 60.,
                    'S' => 1.,
                    _ => 0.,
                };
            v.clear();
        }
        return seconds.round() as u32;
    }
    let Ok(parts) = s
        .split(':')
        .map(|p| p.trim().parse::<u32>())
        .collect::<Result<Vec<_>, _>>()
    else {
        return 0;
    };
    match parts.as_slice() {
        [m] => m.saturating_mul(60),
        [h, m] => h.saturating_mul(3600).saturating_add(m.saturating_mul(60)),
        [h, m, s] => h
            .saturating_mul(3600)
            .saturating_add(m.saturating_mul(60))
            .saturating_add(*s),
        _ => 0,
    }
}
pub(crate) fn window(s: &str) -> Option<Window> {
    static TIME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(\d{1,2}):(\d{2})\s*-\s*(\d{1,2}):(\d{2})").unwrap());
    let captures = TIME.captures(s)?;
    let n = |i: usize| captures[i].parse::<u32>().ok();
    let start = n(1)? * 60 + n(2)?;
    let end = n(3)? * 60 + n(4)?;
    if start >= end || end > 1440 {
        return None;
    }
    let prefix = &s[..captures.get(0)?.start()];
    let mut days = 0;
    let mut months = [1, 12];
    for token in prefix.split(|c: char| !c.is_ascii_alphabetic() && c != '-') {
        let (a, b) = token.split_once('-').unwrap_or((token, token));
        let find = |v: &[&str]| {
            Some((
                v.iter().position(|&s| s == a)?,
                v.iter().position(|&s| s == b)?,
            ))
        };
        if let Some((a, b)) = find(&["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"]) {
            for i in a..=if b < a { b + 7 } else { b } {
                days |= 1 << (i % 7)
            }
        }
        if token.contains('-') {
            if let Some((a, b)) = find(&[
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ]) {
                months = [a as u32 + 1, b as u32 + 1]
            }
        }
    }
    Some([
        if days == 0 { 127 } else { days },
        start,
        end,
        months[0],
        months[1],
    ])
}
fn lanes(tags: &Tags, direction: usize, one: i8) -> Vec<u8> {
    let suffix = if direction == 0 {
        "forward"
    } else {
        "backward"
    };
    let shared = direction == 0 || one == 0;
    let lane_tag = |key: &str| {
        tags.get(format!("{key}:{suffix}").as_str())
            .copied()
            .unwrap_or_else(|| if shared { get(tags, key) } else { "" })
    };
    let spec = lane_tag("turn:lanes");
    let mut movements = if spec.is_empty() {
        let n = tags
            .get(format!("lanes:{suffix}").as_str())
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or_else(|| {
                let count = get(tags, "lanes").parse::<usize>().unwrap_or_default();
                if one == 0 {
                    count / 2
                } else if direction == 0 {
                    count
                } else {
                    0
                }
            });
        if n == 0 || n > 12 {
            return vec![];
        };
        vec![0; n]
    } else {
        spec.split('|')
            .take(255)
            .map(|lane| {
                lane.split(';')
                    .map(|term| match term.trim() {
                        "reverse" => 1,
                        "sharp_left" => 2,
                        "left" => 4,
                        "slight_left" | "merge_to_left" => 8,
                        "through" => 16,
                        "slight_right" | "merge_to_right" => 32,
                        "right" => 64,
                        "sharp_right" => 128,
                        _ => 0,
                    })
                    .fold(0, |m, v| m | v)
            })
            .collect()
    };
    let mut access = vec![0; movements.len()];
    for (key, bit) in [
        ("bus:lanes", 1),
        ("psv:lanes", 1),
        (
            "hov:lanes",
            if number(get(tags, "hov:minimum")) >= 3. {
                32
            } else {
                2
            },
        ),
        ("taxi:lanes", 4),
        ("bicycle:lanes", 8),
        ("motor_vehicle:lanes", 16),
        ("vehicle:lanes", 16),
        ("access:lanes", 16),
        ("motorcar:lanes", 16),
    ] {
        let spec = if direction == 1 {
            get(tags, &format!("{key}:backward"))
        } else {
            lane_tag(key)
        };
        for (value, mask) in spec.split('|').zip(access.iter_mut()) {
            let value = value.trim();
            if (bit == 16 && denied(value))
                || (bit != 16 && matches!(value, "designated" | "official"))
            {
                *mask |= bit
            }
        }
    }
    movements.extend(access);
    movements
}
pub(crate) fn road(t: &Tags, mode: &str, tables: &mut Tables) -> Option<Road> {
    let kind = match get(t, "route") {
        "ferry" => "ferry",
        "shuttle" | "shuttle_train" => "shuttle_train",
        _ => get(t, "highway"),
    };
    let (class, &(_, nominal)) = classes(mode)
        .iter()
        .enumerate()
        .find(|(_, v)| v.0 == kind)?;
    let ferry = matches!(kind, "ferry" | "shuttle_train");
    if ferry {
        if denied(access(t, mode)) {
            return None;
        }
    } else {
        if get(t, "area") == "yes" || mode != "foot" && !matches!(get(t, "ford"), "" | "no") {
            return None;
        }
        let allowed = match mode {
            "car" => {
                matches!(get(t, "seasonal"), "" | "no")
                    && get(t, "winter_road") != "yes"
                    && !denied(first(t, &["motor_vehicle", "vehicle", "access"]))
            }
            "bike" if t.contains_key("bicycle") => {
                !denied(get(t, "bicycle")) && get(t, "bicycle") != "use_sidepath"
            }
            "foot" if t.contains_key("foot") => !denied(get(t, "foot")),
            _ => {
                get(t, "motorroad") != "yes"
                    && ((mode == "foot" && kind == "cycleway")
                        || !(denied(get(t, "access"))
                            || mode == "bike" && matches!(kind, "footway" | "pedestrian")))
            }
        };
        if !allowed {
            return None;
        }
    }
    let round = matches!(get(t, "junction"), "roundabout" | "circular");
    let one = if ferry
        || mode == "foot"
        || mode == "bike"
            && (get(t, "oneway:bicycle") == "no"
                || first(t, &["cycleway", "cycleway:left", "cycleway:right"])
                    .starts_with("opposite"))
    {
        0
    } else {
        match get(t, "oneway") {
            "yes" | "1" | "true" => 1,
            "-1" | "reverse" => -1,
            "no" | "0" | "false" => 0,
            _ if round || matches!(kind, "motorway" | "motorway_link") => 1,
            _ => 0,
        }
    };
    let mut r = Road {
        centre: one != 0
            && (number(get(t, "lanes:both_ways")) > 0.
                || get(t, "turn:lanes:both_ways").contains("left")),
        class: class as u8,
        one,
        name: tables.names.id(first(t, &["name", "ref"]).to_owned()),
        ..Road::default()
    };
    let hov = if number(get(t, "hov:minimum")) >= 3. {
        128
    } else {
        64
    };
    let reserved = match get(t, "access") {
        "psv" | "bus" => 32,
        "hov" => hov,
        _ if get(t, "motor_vehicle") == "psv" || get(t, "motorcar") == "psv" => 32,
        _ if get(t, "hov") == "designated" && !t.contains_key("motorcar") => hov,
        _ => 0,
    };
    let toll = matches!(first(t, &["toll:motorcar", "toll"]), "yes" | "true" | "1");
    let hazmat = !matches!(get(t, "hazmat"), "" | "yes" | "designated");
    let goods = !matches!(
        first(t, &["hgv", "goods"]),
        "" | "yes"
            | "designated"
            | "permissive"
            | "official"
            | "customers"
            | "destination"
            | "permit"
    );
    r.flags = round as u8
        | (toll as u8) << 1
        | (ferry as u8) << 2
        | (hazmat as u8) << 3
        | (goods as u8) << 4
        | reserved;
    r.limit = tables.limits.id([
        measurement(t, &["maxheight:physical", "maxheight"], length),
        measurement(
            t,
            &[
                "maxweight:signed",
                "maxweight",
                "maxweight:hgv",
                "maxweightrating:hgv",
            ],
            weight,
        ),
        measurement(t, &["maxwidth:physical", "maxwidth"], length),
        length(get(t, "maxlength")),
    ]);
    if let Some(price) = ["charge", "toll:charge", "fee"]
        .iter()
        .filter_map(|k| t.get(k))
        .find_map(|s| charge(s))
    {
        r.toll = tables.tolls.id(price)
    }
    if ferry {
        let interval = duration(get(t, "interval"));
        r.wait = if interval == 0 {
            6000
        } else {
            interval.min(3600) as u16 * 5
        };
        r.duration = duration(get(t, "duration"));
    }
    let common = if mode == "car" {
        speed(get(t, "maxspeed"))
    } else {
        0.
    };
    if mode == "car" {
        if let Some((s, w)) = get(t, "maxspeed:conditional").split_once('@') {
            if let Some([days, from, to, m1, m2]) = window(w) {
                let km = speed(s);
                if km > 0. && (common == 0. || km < common) {
                    r.cond = tables
                        .speeds
                        .id([km.round().min(255.) as u32, days, from, to, m1, m2])
                }
            }
        }
    }
    for (d, suffix) in ["forward", "backward"].iter().enumerate() {
        let explicit = if mode == "car" {
            speed(get(t, &format!("maxspeed:{suffix}")))
        } else {
            0.
        };
        let posted = if explicit > 0. { explicit } else { common };
        r.posted[d] = posted as u8;
        let mut km = if posted > 0. { posted } else { nominal as f64 };
        if matches!(
            get(t, "surface"),
            "unpaved"
                | "gravel"
                | "fine_gravel"
                | "dirt"
                | "earth"
                | "ground"
                | "grass"
                | "sand"
                | "mud"
                | "compacted"
                | "pebblestone"
                | "wood"
        ) {
            km = km.min(match mode {
                "car" => 40.,
                "bike" => 12.,
                _ => km,
            })
        }
        if matches!(
            get(t, "smoothness"),
            "bad" | "very_bad" | "horrible" | "very_horrible" | "impassable"
        ) {
            km = km.min(match mode {
                "car" => 30.,
                "bike" => 8.,
                _ => km,
            })
        }
        if mode == "bike" {
            if get(t, "bicycle") == "designated"
                || [
                    "cycleway",
                    "cycleway:both",
                    "cycleway:left",
                    "cycleway:right",
                ]
                .iter()
                .any(|v| {
                    matches!(
                        get(t, v),
                        "lane"
                            | "track"
                            | "opposite_lane"
                            | "opposite_track"
                            | "opposite"
                            | "share_busway"
                            | "opposite_share_busway"
                            | "shared_lane"
                            | "sidepath"
                            | "segregated"
                            | "crossing"
                            | "yes"
                    )
                })
            {
                km *= 1.2
            }
            km = km.min(20.)
        }
        if matches!(
            first(t, &["motor_vehicle", "vehicle", "access"]),
            "customers" | "destination" | "permit"
        ) {
            km = (km * 0.35).max(3.)
        }
        r.speed[d] = km.min(match mode {
            "car" => 130.,
            "bike" => 30.,
            _ => 6.,
        });
        let pick = |key: &str| first(t, &[&format!("{key}:{suffix}"), key]);
        let dest = pick("destination");
        r.sign[d] = tables.signs.id([
            merge_refs(get(t, "ref"), &[]).0,
            clean(get(t, "junction:ref")),
            clean(pick("destination:ref")),
            if dest.is_empty() {
                clean(pick("destination:street"))
            } else {
                clean(dest)
            },
            String::new(),
        ]);
        r.lane[d] = tables.lanes.id(lanes(t, d, one));
        let mut panel = destinations(t, &format!(":{suffix}"));
        if panel.is_empty() && (d == 0 || one == 0) {
            panel = destinations(t, "")
        }
        r.panel[d] = tables.panels.id(panel);
    }
    Some(r)
}
fn destinations(t: &Tags, suffix: &str) -> String {
    let numbers = get(t, &format!("destination:ref:lanes{suffix}"));
    let names = get(t, &format!("destination:lanes{suffix}"));
    if numbers.is_empty() && names.is_empty() {
        return String::new();
    }
    let refs: Vec<_> = numbers.split('|').collect();
    let names: Vec<_> = names.split('|').collect();
    let panel: Vec<_> = (0..refs.len().max(names.len()))
        .map(|i| {
            let r = refs.get(i).copied().unwrap_or("").trim();
            let description = if r.is_empty() {
                names.get(i).copied().unwrap_or("")
            } else {
                r
            };
            description.split(';').next().unwrap_or("").trim()
        })
        .collect();
    if panel.iter().any(|s| !s.is_empty()) {
        panel.join("|")
    } else {
        String::new()
    }
}

pub(crate) fn merge_refs(base: &str, refs: &[(String, String)]) -> (String, String) {
    if base.is_empty() && refs.is_empty() {
        return Default::default();
    }
    let key = |v: &str| {
        v.chars()
            .filter(|&c| !c.is_whitespace() && c != '-')
            .collect::<String>()
            .to_uppercase()
    };
    let digits = |v: &str| v.chars().filter(char::is_ascii_digit).collect::<String>();
    let mut parts = Vec::new();
    for part in std::iter::once(base)
        .chain(refs.iter().map(|(v, _)| v.as_str()))
        .flat_map(|s| s.split(';'))
        .map(str::trim)
    {
        if part.is_empty() {
            continue;
        }
        if parts.iter().any(|p: &&str| {
            key(p) == key(part)
                || (!part.chars().any(|c| c.is_ascii_alphabetic())
                    && !digits(part).is_empty()
                    && digits(part) == digits(p))
        }) {
            continue;
        }
        parts.push(part)
    }
    let leading = parts.first().copied().unwrap_or("");
    let network = refs
        .iter()
        .find(|(r, _)| key(leading) == key(r))
        .filter(|p| !p.1.is_empty())
        .or_else(|| {
            refs.iter().find(|(r, n)| {
                let a = leading
                    .chars()
                    .take_while(char::is_ascii_alphabetic)
                    .collect::<String>();
                let b = n
                    .rsplit_once(':')
                    .and_then(|(_, s)| s.strip_suffix("-road"))
                    .unwrap_or("");
                !digits(r).is_empty()
                    && digits(r) == digits(leading)
                    && (a.is_empty() || b.is_empty() || a.eq_ignore_ascii_case(b))
            })
        })
        .map(|p| p.1.clone())
        .unwrap_or_default();
    (parts.join(";"), network)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_access_and_contraflow() {
        let mut tables = Tables::default();
        let mut t = Tags::from([
            ("highway", "residential"),
            ("oneway", "yes"),
            ("oneway:bicycle", "no"),
        ]);
        assert_eq!(road(&t, "car", &mut tables).unwrap().one, 1);
        for mode in ["bike", "foot"] {
            assert_eq!(road(&t, mode, &mut tables).unwrap().one, 0);
        }
        t.insert("access", "private");
        t.insert("foot", "yes");
        assert!(road(&t, "car", &mut tables).is_none());
        assert!(road(&t, "foot", &mut tables).is_some());
        let mut barrier = Tags::from([("barrier", "bollard")]);
        assert!(blocked(&barrier, "car"));
        assert!(!blocked(&barrier, "foot"));
        barrier.insert("motor_vehicle", "permissive");
        assert!(!blocked(&barrier, "car"));
    }

    #[test]
    fn pedestrian_delay_at_combined_stop_and_rail_crossing() {
        let tags = Tags::from([("highway", "stop"), ("railway", "level_crossing")]);
        assert_eq!(junction(&tags, "foot"), ([2; 2], [30; 2]));
        assert_eq!(junction(&tags, "car"), ([2; 2], [20; 2]));
    }

    #[test]
    fn limits_and_time_windows() {
        let mut tables = Tables::default();
        let tags = Tags::from([
            ("highway", "primary"),
            ("maxspeed", "50"),
            ("maxheight", "13'6\""),
            ("maxweight", "12,5 t"),
            ("maxwidth", "3.5"),
            ("toll:charge", "5.50 CAD"),
            ("maxspeed:conditional", "30 @ (Sep-Jun Mo-Fr 07:30-16:00)"),
        ]);
        let r = road(&tags, "car", &mut tables).unwrap();
        assert_eq!(r.posted, [50; 2]);
        assert_eq!(
            tables.limits.list[r.limit as usize - 1],
            [411, 12500, 350, 0]
        );
        assert_eq!(tables.tolls.list[r.toll as usize - 1], (550, "CAD".into()));
        assert_eq!(
            tables.speeds.list[r.cond as usize - 1],
            [30, 31, 450, 960, 9, 6]
        );
        assert!(window("sunrise-sunset").is_none());
    }

    #[test]
    fn ferry_wait_is_half_the_interval_and_duration_prices_crossing() {
        let t = Tags::from([
            ("route", "ferry"),
            ("duration", "01:30"),
            ("interval", "PT20M"),
        ]);
        let r = road(&t, "car", &mut Tables::default()).unwrap();
        assert_eq!((r.duration, r.wait), (5400, 6000));
    }
}

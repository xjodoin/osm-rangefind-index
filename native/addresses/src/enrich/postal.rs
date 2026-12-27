use super::{coordinate, item, join, url, Record};
use anyhow::Result;
use rustc_hash::FxHashMap;
use serde_json::{json, Value};
use std::cmp::Reverse;

const SMALL_PLACES_CAP: usize = 16;

enum Places {
    Small(Vec<(String, String, u64)>),
    Large(FxHashMap<(String, String), u64>),
}

impl Places {
    fn new(city: &str, state: &str) -> Self {
        Self::Small(vec![(city.to_owned(), state.to_owned(), 1)])
    }

    fn add(&mut self, city: &str, state: &str) {
        match self {
            Self::Small(items) => {
                if let Some((_, _, count)) =
                    items.iter_mut().find(|(c, st, _)| c == city && st == state)
                {
                    *count += 1;
                    return;
                }
                if items.len() < SMALL_PLACES_CAP {
                    items.push((city.to_owned(), state.to_owned(), 1));
                    return;
                }
                let mut map =
                    FxHashMap::with_capacity_and_hasher(items.len() + 1, Default::default());
                for (c, st, count) in items.drain(..) {
                    map.insert((c, st), count);
                }
                map.insert((city.to_owned(), state.to_owned()), 1);
                *self = Self::Large(map);
            }
            Self::Large(map) => {
                if let Some(count) = map
                    .iter_mut()
                    .find_map(|((c, st), count)| (c == city && st == state).then_some(count))
                {
                    *count += 1;
                    return;
                }
                map.insert((city.to_owned(), state.to_owned()), 1);
            }
        }
    }

    fn sorted(&self) -> Vec<(&str, &str, u64)> {
        let mut out = match self {
            Self::Small(items) => items
                .iter()
                .map(|(c, st, count)| (c.as_str(), st.as_str(), *count))
                .collect::<Vec<_>>(),
            Self::Large(map) => map
                .iter()
                .map(|((c, st), count)| (c.as_str(), st.as_str(), *count))
                .collect::<Vec<_>>(),
        };
        out.sort_unstable_by(|a, b| (Reverse(a.2), a.0, a.1).cmp(&(Reverse(b.2), b.0, b.1)));
        out
    }
}

struct Area {
    lat: f64,
    lon: f64,
    south: f64,
    west: f64,
    north: f64,
    east: f64,
    samples: u64,
    addresses: u64,
    places: Places,
    providers_mask: u64,
    providers_extra: Vec<usize>,
}

impl Area {
    fn new(i: usize, r: &Record, address: bool) -> Self {
        let mut area = Self {
            lat: r.lat,
            lon: r.lon,
            south: r.lat,
            west: r.lon,
            north: r.lat,
            east: r.lon,
            samples: 1,
            addresses: u64::from(address),
            places: Places::new(&r.city, &r.state),
            providers_mask: 0,
            providers_extra: Vec::new(),
        };
        area.record_provider(i);
        area
    }

    fn add(&mut self, i: usize, r: &Record, address: bool) {
        self.lat += r.lat;
        self.lon += r.lon;
        self.south = self.south.min(r.lat);
        self.west = self.west.min(r.lon);
        self.north = self.north.max(r.lat);
        self.east = self.east.max(r.lon);
        self.samples += 1;
        self.addresses += u64::from(address);
        self.places.add(&r.city, &r.state);
        self.record_provider(i);
    }

    fn record_provider(&mut self, i: usize) {
        if i < 64 {
            self.providers_mask |= 1u64 << i;
        } else if !self.providers_extra.contains(&i) {
            self.providers_extra.push(i);
        }
    }

    fn provider_indices(&self) -> Vec<usize> {
        let mut out = Vec::new();
        let mut mask = self.providers_mask;
        while mask != 0 {
            let bit = mask.trailing_zeros() as usize;
            out.push(bit);
            mask &= mask - 1;
        }
        if !self.providers_extra.is_empty() {
            let mut extra = self.providers_extra.clone();
            extra.sort_unstable();
            out.extend(extra);
        }
        out
    }
}

pub(super) struct Postal {
    providers: Vec<(String, String)>,
    areas: FxHashMap<String, FxHashMap<String, Area>>,
}

impl Postal {
    pub(super) fn new(sources: &[Value]) -> Self {
        let providers = sources
            .iter()
            .map(|s| (item(&s["name"]).to_owned(), url(s).to_owned()))
            .collect();
        Self {
            providers,
            areas: FxHashMap::default(),
        }
    }

    pub(super) fn add(&mut self, i: usize, r: &Record, address: bool) {
        let country = if r.country.is_empty() {
            "XX"
        } else {
            &r.country
        };
        if let Some(by_code) = self.areas.get_mut(country) {
            if let Some(area) = by_code.get_mut(r.postcode.as_str()) {
                area.add(i, r, address);
            } else {
                by_code.insert(r.postcode.clone(), Area::new(i, r, address));
            }
        } else {
            let mut by_code = FxHashMap::default();
            by_code.insert(r.postcode.clone(), Area::new(i, r, address));
            self.areas.insert(country.to_owned(), by_code);
        }
    }

    pub(super) fn documents(&self, mut emit: impl FnMut(&str) -> Result<()>) -> Result<()> {
        let mut countries = self.areas.iter().collect::<Vec<_>>();
        countries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        for (key, by_code) in countries {
            let country = if key == "XX" { "" } else { key.as_str() };
            let mut codes = by_code.iter().collect::<Vec<_>>();
            codes.sort_unstable_by(|a, b| a.0.cmp(b.0));
            for (code, area) in codes {
                let mut body = "postal code".to_owned();
                let mut primary = None;
                let mut aliases = Vec::new();
                for (city, state, _) in area.places.sorted() {
                    for s in [city, state] {
                        if !s.is_empty() {
                            body.push(' ');
                            body.push_str(s)
                        }
                    }
                    if primary.is_none() {
                        primary = Some((city, state))
                    } else {
                        aliases.push(join(&[code.as_str(), city], ", "))
                    }
                }
                if !country.is_empty() {
                    body.push(' ');
                    body.push_str(country)
                }
                let (city, state) = primary.unwrap_or_default();
                let name = join(&[code.as_str(), city], ", ");
                let mut source_names = Vec::new();
                let mut link = "";
                for idx in area.provider_indices() {
                    let (pname, purl) = &self.providers[idx];
                    if source_names.is_empty() {
                        link = purl.as_str();
                    }
                    source_names.push(pname.as_str());
                }
                let source = source_names.join(", ");
                let id = format!(
                    "postal/{}/{}",
                    if country.is_empty() {
                        "unknown"
                    } else {
                        country
                    },
                    code.replace(char::is_whitespace, "")
                );
                let mut doc = json!({"id":id});
                if !link.is_empty() {
                    doc["url"] = json!(link)
                }
                doc["name"] = json!(name);
                doc["search_name"] = json!(name);
                if !aliases.is_empty() {
                    doc["aliases"] = json!(aliases)
                }
                doc["postal_lookup"] = json!(code);
                doc["body"] = json!(body);
                if !city.is_empty() {
                    doc["city"] = json!(city)
                }
                if !state.is_empty() {
                    doc["state"] = json!(state)
                }
                doc["postcode"] = json!(code);
                if !country.is_empty() {
                    doc["country"] = json!(country)
                }
                doc["source"] = json!(source);
                doc["category"] = json!("boundary");
                doc["type"] = json!("postal_code");
                if area.addresses > 0 {
                    doc["address_count"] = json!(area.addresses)
                }
                doc["sample_count"] = json!(area.samples);
                doc["bbox"] = json!([
                    coordinate(area.south),
                    coordinate(area.west),
                    coordinate(area.north),
                    coordinate(area.east)
                ]);
                doc["lat"] = coordinate(area.lat / area.samples as f64);
                doc["lon"] = coordinate(area.lon / area.samples as f64);
                emit(&serde_json::to_string(&doc)?)?;
            }
        }
        Ok(())
    }
}

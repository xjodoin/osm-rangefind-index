//! Keep frequently repeated street suffixes hot and avoid random SQLite
//! reads for absent OSM keys. The Bloom filter cannot accept a duplicate
//! by itself, since every positive result is checked against the database.
use super::{join, keys, normalize, Record};
use std::{
    collections::{hash_map::RandomState, HashMap},
    hash::BuildHasher,
};

pub(super) struct BaseFilter {
    seed: RandomState,
    bits: Vec<u64>,
}

impl BaseFilter {
    pub(super) fn new(bytes: u64) -> Self {
        // A 16 MiB cap covers 4M distinct keys with ~0.33% false positives.
        let words = (bytes / 512).clamp(1024, 1 << 21).next_power_of_two() as usize;
        Self {
            seed: RandomState::new(),
            bits: vec![0; words],
        }
    }
    fn positions(&self, key: &str) -> [(usize, u64); 2] {
        let h = self.seed.hash_one(key);
        [h, h >> 32].map(|value| {
            (
                (value as usize >> 6) & (self.bits.len() - 1),
                1u64 << (value & 63),
            )
        })
    }
    pub(super) fn insert(&mut self, key: &str) {
        for (word, mask) in self.positions(key) {
            self.bits[word] |= mask
        }
    }
    pub(super) fn possible(&self, key: &str) -> bool {
        !key.is_empty()
            && self
                .positions(key)
                .iter()
                .all(|&(word, mask)| self.bits[word] & mask != 0)
    }
}

#[derive(Default)]
pub(super) struct Streets {
    cache: HashMap<String, (String, String)>,
    bytes: usize,
}

// Authority keys are sorted ASCII tokens. A bare numeric house number
// never expands as an abbreviation, direction or ordinal, and is separated
// from the street by a space. Insert it in the already normalized suffix.
fn with_number(number: &str, suffix: &str) -> String {
    if suffix.is_empty() {
        return number.to_owned();
    }
    let mut result = String::with_capacity(number.len() + suffix.len() + 1);
    let mut inserted = false;
    for token in suffix.split(' ') {
        if !inserted && number < token {
            result.push_str(number);
            result.push(' ');
            inserted = true;
        }
        result.push_str(token);
        result.push(' ');
    }
    if inserted {
        result.pop();
    } else {
        result.push_str(number)
    }
    result
}

impl Streets {
    pub(super) fn candidate(&mut self, r: &Record) -> (String, String) {
        let number = r.house_number.as_str();
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return keys(number, &r.street, &r.city, &r.state, &r.country);
        }
        let suffix = format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}",
            r.street, r.city, r.state, r.country
        );
        if self.bytes >= 16 * 1024 * 1024 || self.cache.len() >= 100_000 {
            self.cache.clear();
            self.bytes = 0;
        }
        let size = suffix.len();
        let (full, loose) = self.cache.entry(suffix).or_insert_with(|| {
            let full = normalize(&join(&[&r.street, &r.city, &r.state, &r.country], " "));
            let loose = if r.city.is_empty() {
                String::new()
            } else {
                normalize(&join(&[&r.street, &r.city], " "))
            };
            self.bytes += size + full.len() + loose.len();
            (full, loose)
        });
        (
            with_number(number, full),
            if r.city.is_empty() {
                String::new()
            } else {
                with_number(number, loose)
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn number_insertion_matches_query_engine() {
        for number in ["1", "001", "02", "12", "800000", "9999"] {
            for suffix in [
                "",
                "One",
                "North East Drive",
                "Rue de la Paix, Québec",
                "First Avenue",
                "1 12 120 2 21",
                "1 1 1",
                "南区 町 3",
            ] {
                assert_eq!(
                    with_number(number, &normalize(suffix)),
                    normalize(&format!("{number} {suffix}"))
                );
            }
        }
    }
}

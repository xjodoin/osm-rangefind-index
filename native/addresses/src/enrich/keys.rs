//! Keep frequently repeated street suffixes hot and hash address keys with
//! 128-bit xxh3 for exact in-memory deduplication without SQLite round-trips.
use super::{join, keys, normalize, Record};
use rustc_hash::FxHashMap;
use std::fmt::Write as _;
use xxhash_rust::xxh3::{xxh3_128, Xxh3};

pub(super) fn key_hash(key: &str) -> u128 {
    xxh3_128(key.as_bytes())
}

pub(super) fn prefixed_hash(prefix: &[u8], body: &str) -> u128 {
    let mut hasher = Xxh3::new();
    hasher.update(prefix);
    hasher.update(body.as_bytes());
    hasher.digest128()
}

#[derive(Default)]
pub(super) struct Streets {
    cache: FxHashMap<String, (String, String)>,
    scratch: String,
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
        self.scratch.clear();
        let _ = write!(
            self.scratch,
            "{}\u{1f}{}\u{1f}{}\u{1f}{}",
            r.street, r.city, r.state, r.country
        );
        let (full, loose) = if let Some(entry) = self.cache.get(self.scratch.as_str()) {
            entry
        } else {
            if self.bytes >= 16 * 1024 * 1024 || self.cache.len() >= 100_000 {
                self.cache.clear();
                self.bytes = 0;
            }
            let suffix = self.scratch.clone();
            let full = normalize(&join(&[&r.street, &r.city, &r.state, &r.country], " "));
            let loose = if r.city.is_empty() {
                String::new()
            } else {
                normalize(&join(&[&r.street, &r.city], " "))
            };
            self.bytes += suffix.len() + full.len() + loose.len();
            self.cache.entry(suffix).or_insert((full, loose))
        };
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

    #[test]
    fn prefixed_hash_matches_concat() {
        for s in [
            "",
            "12 main st",
            "rue de la paix quebec",
            "東京都中央区 1-1",
        ] {
            assert_eq!(prefixed_hash(b"f\x1f", s), key_hash(&format!("f\u{1f}{s}")));
            assert_eq!(prefixed_hash(b"l\x1f", s), key_hash(&format!("l\u{1f}{s}")));
        }
    }
}

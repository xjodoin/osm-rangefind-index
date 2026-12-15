//! Compact geographic routing bounds for a shard. The reader understands
//! up to eight rectangles. A count-balanced tree can spend most of them
//! in the densest city, then join a remote point to a continent.
use std::collections::HashMap;

type Rect = [i32; 4];

fn union(a: Rect, b: Rect) -> Rect {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

fn area(b: Rect) -> u64 {
    // A shard at a single latitude can still cross the date line.
    u64::from(b[0].abs_diff(b[2]).max(1)) * u64::from(b[1].abs_diff(b[3]))
}

#[derive(Default)]
pub struct Coverage {
    bins: HashMap<(i32, i32), Rect>,
}

impl Coverage {
    /// Add an E7 point or a conservative, non-wrapping E7 envelope.
    /// Keep the actual extremes in each quarter-degree bin. Memory scales
    /// with occupied bins, independent of the number of indexed points.
    pub fn include(&mut self, b: Rect) {
        let key = (b[0].div_euclid(2_500_000), b[1].div_euclid(2_500_000));
        let entry = self.bins.entry(key).or_insert(b);
        *entry = union(*entry, b);
    }

    pub fn finish(self) -> Vec<[f64; 4]> {
        if self.bins.is_empty() {
            return Vec::new();
        }
        let mut todo = vec![Group::new(self.bins.into_values().collect())];
        while todo.len() < 8 {
            let Some(index) = (0..todo.len())
                .max_by_key(|&i| todo[i].gain)
                .filter(|&i| todo[i].gain > 0)
            else {
                break;
            };
            let mut group = todo.swap_remove(index);
            let right = group.items.split_off(group.cut);
            todo.push(Group::new(group.items));
            todo.push(Group::new(right));
        }
        let mut result: Vec<_> = todo.into_iter().map(|g| g.bounds).collect();
        result.sort_unstable();
        result
            .into_iter()
            .map(|[s, w, n, e]| {
                // Round outward even for negative coordinates.
                let down = |v: i32| f64::from(v.div_euclid(10_000)) / 1000.;
                [down(s), down(w), -down(-n), -down(-e)]
            })
            .collect()
    }
}

struct Group {
    items: Vec<Rect>,
    bounds: Rect,
    cut: usize,
    gain: u64,
}

impl Group {
    // Compare both axes and every split of the occupied bins. Prefix
    // and suffix unions keep every point in one of the two children.
    fn new(mut items: Vec<Rect>) -> Self {
        let bounds = items.iter().copied().reduce(union).unwrap();
        let (mut gain, mut axis, mut cut) = (0, 0, 0);
        let sort = |items: &mut [Rect], dim: usize| items.sort_unstable_by_key(|b| (b[dim], *b));
        if items.len() > 1 {
            let mut suffix = vec![bounds; items.len()];
            for dim in 0..2 {
                sort(&mut items, dim);
                let end = items.len() - 1;
                suffix[end] = items[end];
                for i in (1..end).rev() {
                    suffix[i] = union(items[i], suffix[i + 1]);
                }
                let mut left = items[0];
                for i in 1..items.len() {
                    let saved = area(bounds).saturating_sub(area(left) + area(suffix[i]));
                    if saved > gain {
                        (gain, axis, cut) = (saved, dim, i);
                    }
                    left = union(left, items[i]);
                }
            }
            if axis == 0 && gain > 0 {
                sort(&mut items, axis);
            }
        }
        Self {
            items,
            bounds,
            cut,
            gain,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(points: impl Iterator<Item = Rect>) -> Vec<[f64; 4]> {
        let mut c = Coverage::default();
        for point in points {
            c.include(point);
        }
        c.finish()
    }

    #[test]
    fn a_remote_point_does_not_fill_the_empty_space_between_clusters() {
        let city = [520_000_000, -80_000_000, 532_000_000, -70_000_000];
        let remote = [401_600_336, -740_188_194, 401_600_336, -740_188_194];
        let cover = bounds(std::iter::repeat_n(city, 1000).chain([remote]));
        assert_eq!(
            cover,
            vec![[40.16, -74.019, 40.161, -74.018], [52., -8., 53.2, -7.]]
        );
    }

    #[test]
    fn a_single_latitude_can_also_cross_the_date_line() {
        let result = bounds(
            [
                [0, -1_800_000_000, 0, -1_800_000_000],
                [0, 1_799_999_999, 0, 1_799_999_999],
            ]
            .into_iter(),
        );
        assert_eq!(result.len(), 2);
        assert!(result.iter().all(|r| r[1] > 179. || r[3] < -179.));
    }

    #[test]
    fn every_cell_survives_grouping_and_rounding_in_either_order() {
        let mut state = 73u32;
        let mut sample = |limit: u32| {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            (i64::from(state % limit) - i64::from(limit / 2)) as i32
        };
        let mut points: Vec<_> = (0..12000)
            .map(|_| {
                let y = sample(1_799_000_000);
                let x = sample(3_599_000_000);
                [y, x, y + 10000, x + 10000]
            })
            .collect();
        points.push([0; 4]);
        let boxes = bounds(points.iter().copied());
        assert_eq!(boxes, bounds(points.iter().rev().copied()));
        assert!((1..=8).contains(&boxes.len()));
        for b in points {
            let [s, w, n, e] = b.map(|v| v as f64 / 1e7);
            assert!(boxes
                .iter()
                .any(|r| r[0] <= s && r[1] <= w && r[2] >= n && r[3] >= e));
        }
    }
}

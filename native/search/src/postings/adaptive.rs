//! Select among codecs supported by RFPS v6. Keeping equal impacts in
//! contiguous runs preserves document order for intersections and ties.
use crate::binary::{compressed, Encode};

fn alternatives(rows: &[(u32, usize)]) -> [Vec<u8>; 3] {
    let groups = || rows.chunk_by(|a, b| a.1 == b.1);
    let n = groups().count();
    let mut runs = Vec::new();
    let mut dense = Vec::new();
    let mut packed = Vec::new();
    // Avoid allocating masks for sparse doc IDs or scanning empty spans.
    let use_mask = groups().all(|g| g.last().unwrap().0 - g[0].0 < 8 * g.len() as u32);
    for bytes in [&mut runs, &mut packed, &mut dense] {
        bytes.var(n);
    }
    for group in groups() {
        let (first, impact) = group[0];
        let len = group.len();
        runs.seq(&[impact, len, first as usize + 1]);
        let mut max = 0;
        for docs in group.windows(2) {
            let gap = docs[1].0 - docs[0].0;
            runs.var(gap as usize);
            max = max.max(gap);
        }
        if use_mask {
            let span = (group[len - 1].0 - first) as usize + 1;
            let bytes = span.div_ceil(8);
            dense.seq(&[impact, first as usize, span, bytes]);
            let pos = dense.len();
            dense.resize(pos + bytes, 0);
            for &(doc, _) in group {
                let d = (doc - first) as usize;
                dense[pos + d / 8] |= 1 << (d % 8);
            }
        }
        let bits = (u32::BITS - max.leading_zeros()) as usize;
        packed.seq(&[
            impact,
            len,
            first as usize,
            bits,
            (bits * (len - 1)).div_ceil(8),
        ]);
        let (mut buffer, mut pending) = (0u64, 0);
        for docs in group.windows(2) {
            buffer |= u64::from(docs[1].0 - docs[0].0) << pending;
            pending += bits;
            while pending >= 8 {
                packed.push(buffer as u8);
                pending -= 8;
                buffer >>= 8;
            }
        }
        if pending != 0 {
            packed.push(buffer as u8);
        }
    }
    if !use_mask {
        dense.clear();
    }
    [runs, dense, packed]
}

/// External members can be compared after compression. Inline blocks share
/// a gzip stream, so require a substantial raw saving before changing them.
pub(super) fn select(
    rows: &[(u32, usize)],
    original: &mut Vec<u8>,
    mut encoded: Option<&mut Vec<u8>>,
) -> usize {
    if rows.len() < 5 || rows.windows(2).any(|w| w[0].0 >= w[1].0) {
        return 0;
    }
    let mut best = 0;
    let mut limit = original.len() * 7 / 8;

    for (i, candidate) in alternatives(rows).into_iter().enumerate() {
        if candidate.is_empty() {
            continue;
        }
        if let Some(current) = encoded.as_deref_mut() {
            let shorter = compressed(&candidate);
            if shorter.len() >= current.len() {
                continue;
            }
            *current = shorter;
        } else if candidate.len() >= limit {
            continue;
        }
        limit = candidate.len();
        *original = candidate;
        best = i + 1;
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use rangefind::codec::postings::{decode_posting_bytes, lookup_posting_bytes, BlockCodec};
    use std::collections::BTreeSet;

    #[test]
    fn every_codec_preserves_order_scores_and_subset_lookups() {
        for stride in [1, 2, 7, 8, 129, 8192, 1_000_001] {
            for len in [1, 2, 7, 31, 127, 128, 255, 256] {
                let records: Vec<_> = (0..len)
                    .map(|i| {
                        (
                            90000 + i * stride + (i / 7),
                            ((i / 17) % 4 + 1) as usize * 256,
                        )
                    })
                    .collect();
                let targets: BTreeSet<_> = records.iter().step_by(3).map(|r| r.0).collect();
                let expected: Vec<_> = records
                    .iter()
                    .flat_map(|&(d, s)| [d as i32, s as i32])
                    .collect();
                let subset: Vec<_> = records
                    .iter()
                    .filter(|r| targets.contains(&r.0))
                    .flat_map(|&(d, s)| [d as i32, s as i32])
                    .collect();
                for (index, bytes) in alternatives(&records).into_iter().enumerate() {
                    if bytes.is_empty() {
                        assert_eq!(index, 1);
                        continue;
                    }
                    let codec = BlockCodec::from_code(index as u64 + 1);
                    assert_eq!(decode_posting_bytes(&bytes, codec), expected);
                    assert_eq!(lookup_posting_bytes(&bytes, &targets, codec).0, subset);
                }
            }
        }
    }
    #[test]
    fn repeated_or_unsorted_ids_do_not_use_sets() {
        for ids in [[0, 1, 2, 2, 4], [5, 2, 4, 8, 11]] {
            assert_eq!(select(&ids.map(|d| (d, 1)), &mut vec![0; 20], None), 0);
        }
    }
}

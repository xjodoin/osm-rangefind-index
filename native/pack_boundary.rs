//! Content-defined pack boundaries shared by the search and routing writers.
//! A member is the smallest independently decodable unit. Use its existing
//! SHA-256 as a uniform sample, weighted by compressed bytes, so an insertion
//! can resynchronize without splitting any member or hashing its bytes twice.

pub(crate) fn cut(used: usize, size: usize, digest: &[u8; 32], cap: usize) -> bool {
    if used >= cap {
        return true;
    }
    if used < cap / 8 {
        return false;
    }
    // Few cuts before half capacity. Prefer cuts after that, reducing the
    // risk of unrelated boundaries when two streams reach the hard cap.
    let window = if used < cap / 2 { cap } else { cap / 6 };
    let sample = u32::from_le_bytes(digest[..4].try_into().unwrap());
    u64::from(sample) * (window as u64) < (size as u64) << 32
}

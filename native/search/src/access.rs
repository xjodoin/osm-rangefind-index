//! Complete, sparse place facets in final geo tree order. Each bit
//! represents one 1-based facet code, including every value on multi-tag rows.
use crate::binary::object;
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::path::Path;

#[derive(Clone, Copy)]
pub struct Group {
    pub name: &'static str,
    pub magic: &'static [u8; 4],
    pub fields: [&'static str; 3],
}
pub const GROUPS: [Group; 3] = [
    Group {
        name: "access",
        magic: b"RFAX",
        fields: ["wheelchair", "toilets_wheelchair", "payment_contactless"],
    },
    Group {
        name: "service",
        magic: b"RFSV",
        fields: ["delivery", "takeaway", "drive_through"],
    },
    Group {
        name: "amenity",
        magic: b"RFAM",
        fields: ["internet_access", "outdoor_seating", "reservation"],
    },
];
pub const MAX_ROWS: usize = 262_144;

pub fn publish(
    group: Group,
    dir: &Path,
    geo: &mut Value,
    rows: impl IntoIterator<Item = (usize, [u16; 3], u16)>,
) -> Result<()> {
    let location = &mut geo["fields"]["location"];
    let total = location["total"].as_u64().unwrap();
    if total > u32::MAX as u64 {
        return Ok(());
    }
    let size = location["leaf_size"].as_u64().unwrap();
    let mut raw = group.magic.to_vec();
    for word in [1u32, total as u32, size as u32, 0] {
        raw.extend(word.to_le_bytes());
    }
    let mut previous = None;
    let mut count = 0u32;
    for (position, masks, kind) in rows {
        if count as usize >= MAX_ROWS {
            return Ok(());
        }
        ensure!(position < total as usize && Some(position) > previous && masks != [0; 3]);
        previous = Some(position);
        raw.extend((position as u32).to_le_bytes());
        for mask in masks {
            raw.extend(mask.to_le_bytes());
        }
        raw.extend(kind.to_le_bytes());
        count += 1;
    }
    if count == 0 {
        return Ok(());
    }
    raw[16..20].copy_from_slice(&count.to_le_bytes());
    let (file, digest, bytes) = object(dir, &format!("geo/{}", group.name), &raw)?;
    location[group.name] = json!({
        "format":format!("rf-{}-v1",group.name), "file":file, "content_hash":digest, "bytes":bytes,
        "logical_bytes":raw.len(), "rows":count, "root_hash":location["directory"]["content_hash"]
    });
    Ok(())
}

//! Test-only size probe. Compare the existing gzip members with a trial
//! page-local string table using implicit first-occurrence ordinals. No index
//! is written. New value tags here are intentionally confined to this probe.
use anyhow::Result;
use flate2::read::GzDecoder;
use rf_search::binary::{compressed, Encode};
use serde_json::Value;
use std::{collections::HashMap, env, fs, io::Read, path::PathBuf};

fn var(bytes: &[u8], pos: &mut usize) -> usize {
    let mut v = 0;
    for shift in (0..63).step_by(7) {
        let b = bytes[*pos];
        *pos += 1;
        v |= ((b & 127) as usize) << shift;
        if b < 128 {
            return v;
        }
    }
    panic!("invalid varint")
}
fn measure(raw: &[u8], fields: &[Value], only_address: bool) -> usize {
    let mut pos = 4;
    assert_eq!(&raw[..4], b"RFPC");
    assert_eq!(var(raw, &mut pos), 1);
    let count = var(raw, &mut pos);
    assert_eq!(var(raw, &mut pos), fields.len());
    let mut dst = raw[..pos].to_vec();
    let mut seen = HashMap::new();
    for field in fields {
        let enabled = !only_address
            || matches!(
                field.as_str().unwrap(),
                "house_number"
                    | "street"
                    | "unit"
                    | "city"
                    | "district"
                    | "country"
                    | "postcode"
                    | "state"
                    | "source"
                    | "category"
                    | "type"
                    | "suburb"
            );
        for _ in 0..count {
            let start = pos;
            let tag = raw[pos];
            pos += 1;
            match tag {
                0..=2 => {}
                3 => pos += 8,
                4 | 6 => {
                    let n = var(raw, &mut pos);
                    let key = &raw[pos..pos + n];
                    pos += n;
                    if tag == 4 && enabled && n > 1 {
                        if let Some(&reference) = seen.get(key) {
                            dst.push(8);
                            dst.var(reference);
                            continue;
                        }
                        seen.insert(key, seen.len());
                    }
                }
                5 => {
                    let n = var(raw, &mut pos);
                    for _ in 0..n {
                        let len = var(raw, &mut pos);
                        pos += len;
                    }
                }
                7 => {
                    var(raw, &mut pos);
                }
                _ => panic!("unsupported value"),
            }
            dst.extend_from_slice(&raw[start..pos]);
        }
    }
    assert_eq!(pos, raw.len());
    compressed(&dst).len()
}
fn main() -> Result<()> {
    for arg in env::args_os().skip(1) {
        let dir = PathBuf::from(arg);
        let m: Value = serde_json::from_slice(&fs::read(dir.join("manifest.min.json"))?)?;
        let pages = &m["docs"]["pages"];
        let fields = pages["fields"].as_array().unwrap();
        let p = &pages["pointers"];
        let offsets = fs::read(dir.join(p["file"].as_str().unwrap()))?;
        let mut current = u32::MAX;
        let mut pack = vec![];
        let mut sizes = [0usize; 4];
        for record in offsets[p["dataOffset"].as_u64().unwrap() as usize..]
            .chunks_exact(p["recordBytes"].as_u64().unwrap() as usize)
        {
            let mut pos = 0;
            let mut field = |key: &str| {
                let n = p["widths"][key].as_u64().unwrap() as usize;
                let mut b = [0; 4];
                b[..n].copy_from_slice(&record[pos..pos + n]);
                pos += n;
                u32::from_le_bytes(b)
            };
            let file = field("pack");
            if file != current {
                pack = fs::read(
                    dir.join("docs/page-packs")
                        .join(p["pack_table"][file as usize].as_str().unwrap()),
                )?;
                current = file;
            }
            let offset = field("offset") as usize;
            let n = field("length") as usize;
            let mut raw = vec![];
            GzDecoder::new(&pack[offset..offset + n]).read_to_end(&mut raw)?;
            let full = measure(&raw, fields, false);
            let address = measure(&raw, fields, true);
            sizes[0] += n;
            sizes[1] += address;
            sizes[2] += full;
            sizes[3] += n.min(address).min(full);
        }
        println!(
            "{} compressed={} address_table={} all_strings={} best_per_page={}",
            dir.display(),
            sizes[0],
            sizes[1],
            sizes[2],
            sizes[3]
        );
    }
    Ok(())
}

//! Lossless RFPC v3 civic pages. Work on the existing sampled columns, never
//! the full corpus. A page outside this profile retains its RFPC v2 payload.
use super::{Columns8, Encode};

const FIELDS: [&str; 19] = [
    "id",
    "title",
    "name",
    "address",
    "house_number",
    "street",
    "unit",
    "suburb",
    "city",
    "district",
    "state",
    "postcode",
    "country",
    "url",
    "source",
    "category",
    "type",
    "lat",
    "lon",
];
const SOURCE: &str = "OpenAddresses worldwide civic addresses";
const OA_URL: &str = "https://github.com/openaddresses/openaddresses/blob/master/sources/";

/// Only applied to the internal string, null and repeat tags in Column.
fn strings(groups: &[Columns8], field: usize, count: usize) -> Option<[&str; 32]> {
    let mut rows = [""; 32];
    let mut i = 0;
    for group in groups {
        let mut data = group[field].bytes.as_slice();
        while let Some((&tag, rest)) = data.split_first() {
            data = rest;
            let value = match tag {
                0 => "",
                11 if i > 0 => rows[i - 1],
                4 => {
                    let mut size = 0usize;
                    for shift in [0, 7] {
                        let (&b, rest) = data.split_first()?;
                        data = rest;
                        size |= ((b & 127) as usize) << shift;
                        if b < 128 {
                            break;
                        }
                        if shift == 7 {
                            return None;
                        }
                    }
                    if !(1..=4096).contains(&size) {
                        return None;
                    }
                    let (text, rest) = data.split_at_checked(size)?;
                    data = rest;
                    let value = std::str::from_utf8(text).ok()?;
                    if value.starts_with('\u{feff}') {
                        return None;
                    }
                    value
                }
                _ => return None,
            };
            *rows.get_mut(i)? = value;
            i += 1;
        }
    }
    (i == count).then_some(rows)
}

fn common(groups: &[Columns8], field: usize, count: usize) -> Option<&str> {
    let values = strings(groups, field, count)?;
    values[..count]
        .iter()
        .all(|s| *s == values[0])
        .then_some(values[0])
}

// The common OA source, URL and ID prefix are invertible for a subset of
// records. Verify every byte, including the case of the hex identifier.
fn identifiers(out: &mut Vec<u8>, groups: &[Columns8], count: usize) -> Option<()> {
    let ids = strings(groups, 0, count)?;
    let url = common(groups, 13, count)?;
    let source = common(groups, 14, count)?;
    let category = common(groups, 15, count)?;
    let kind = common(groups, 16, count)?;
    if ids[..count].contains(&"") {
        return None;
    }
    if source == SOURCE && category == "address" && kind == "civic_address" {
        if let Some(path) = url
            .strip_prefix(OA_URL)
            .and_then(|s| s.strip_suffix(".json"))
        {
            let head = format!("openaddresses-global/{path}/addresses/");
            if let Some(area) = ids[0]
                .strip_prefix(&head)
                .and_then(|s| s.split_once('/'))
                .map(|p| p.0)
            {
                let prefix = format!("{head}{area}/");
                let mut packed = [0u8; 32 * 8];
                if !path.is_empty()
                    && !area.is_empty()
                    && ids[..count].iter().enumerate().all(|(i, id)| {
                        id.strip_prefix(&prefix).is_some_and(|hex| {
                            !hex.bytes().any(|b| b.is_ascii_uppercase())
                                && hex::decode_to_slice(hex, &mut packed[i * 8..i * 8 + 8]).is_ok()
                        })
                    })
                {
                    out.push(1);
                    out.text(path);
                    out.text(area);
                    out.extend_from_slice(&packed[..count * 8]);
                    return Some(());
                }
            }
        }
    }
    out.push(0);
    for value in [url, source, category, kind] {
        out.text(value)
    }
    for id in &ids[..count] {
        out.text(id)
    }
    Some(())
}

// The first occurrence is a literal. A reference fits in one byte even
// with intervening streets or units. Empty means missing for this profile.
fn locality(out: &mut Vec<u8>, rows: &[&str]) {
    if rows.iter().all(|s| *s == rows[0]) {
        out.push(0);
        out.text(rows[0]);
        return;
    }
    out.push(1);
    for (i, value) in rows.iter().enumerate() {
        if value.is_empty() {
            out.push(0);
        } else if let Some(prev) = rows[..i].iter().position(|s| s == value) {
            out.push((prev + 1) as u8);
        } else {
            out.var(32 + value.len());
            out.extend_from_slice(value.as_bytes());
        }
    }
}

// Zig-zag only canonical nonnegative decimals. A literal leaves the
// predictor intact for the next row. In particular '02' stays '02'.
fn houses(out: &mut Vec<u8>, rows: &[&str]) {
    let mut previous = 0;
    for value in rows {
        if value.len() <= 9
            && (value.len() == 1 || !value.starts_with('0'))
            && value.bytes().all(|b| b.is_ascii_digit())
        {
            if let Ok(number) = value.parse::<i32>() {
                let change = number - previous;
                let zig = ((change << 1) ^ (change >> 31)) as u32;
                out.var(zig as usize + 1);
                previous = number;
                continue;
            }
        }
        out.push(0);
        out.text(value);
    }
}

// Choose the coarsest exact common scale. A high precision coordinate,
// negative zero or an overflowing jump falls back to the original codec.
fn coordinates(out: &mut Vec<u8>, groups: &[Columns8], field: usize, count: usize) -> Option<()> {
    let mut coords = [0i32; 32];
    let mut n = 0;
    for group in groups {
        let (rows, rest) = group[field].bytes.as_chunks::<9>();
        if !rest.is_empty() {
            return None;
        }
        for row in rows {
            if row[0] != 3 {
                return None;
            }
            let v = f64::from_le_bytes(row[1..].try_into().ok()?);
            let e7 = (v * 1e7).round() as i32;
            if (e7 as f64 / 1e7).to_bits() != v.to_bits() {
                return None;
            }
            *coords.get_mut(n)? = e7;
            n += 1;
        }
    }
    if n != count {
        return None;
    }
    let mut places = 7;
    while places > 0 && coords[..n].iter().all(|c| c % 10 == 0) {
        for c in &mut coords[..n] {
            *c /= 10
        }
        places -= 1;
    }
    out.push(places);
    let mut previous = 0;
    for &c in &coords[..n] {
        out.zig(c.checked_sub(previous)?);
        previous = c;
    }
    Some(())
}

pub(super) fn encode(groups: &[Columns8], fields: &[&str], count: usize) -> Option<Vec<u8>> {
    if !fields.starts_with(&FIELDS) || !(1..=32).contains(&count) {
        return None;
    }
    for group in groups {
        // Tags verify that the v2 title is the exact civic expansion and
        // both the name and address are byte-for-byte copies of that title.
        for (index, tag) in [(1, 10), (2, 8), (3, 8)] {
            if !group[index].bytes.iter().all(|b| *b == tag) {
                return None;
            }
        }
        if group[FIELDS.len()..]
            .iter()
            .any(|col| col.bytes.iter().any(|b| *b != 0))
        {
            return None;
        }
    }
    let mut out = Vec::with_capacity(64 + count * 40);
    out.extend_from_slice(b"RFPC\x03");
    out.seq(&[count, fields.len()]);
    identifiers(&mut out, groups, count)?;
    let numbers = strings(groups, 4, count)?;
    houses(&mut out, &numbers[..count]);
    for field in 5..=12 {
        let values = strings(groups, field, count)?;
        locality(&mut out, &values[..count]);
    }
    coordinates(&mut out, groups, 17, count)?;
    coordinates(&mut out, groups, 18, count)?;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docs::{Column, Pages};
    use serde_json::{json, Value};

    fn encode_rows(docs: &[Value]) -> Option<Vec<u8>> {
        let mut columns = vec![Column::default(); FIELDS.len()];
        for (i, doc) in docs.iter().enumerate() {
            for (column, field) in columns.iter_mut().zip(FIELDS) {
                if !column.template(doc, field, i == 0) {
                    column.add(&doc[field], field, true).unwrap();
                }
            }
        }
        encode(&[columns], &FIELDS, docs.len())
    }

    fn row(i: usize) -> Value {
        let title = ["1 A, Q, X", "x-02 B, Q, X", "3 A, Q, X"][i];
        json!({"id":(i+1).to_string(),"title":title,"name":title,"address":title,"street":(["A","B","A"][i]),
            "unit": if i==1 {Some("x")} else {None},"house_number":(["1","02","3"][i]),"city":"Q","country":"X",
            "source":"S","category":"C","type":"T","url":"u","lat":i+1,"lon":([0.0,1e-7,-1e-7][i])})
    }

    #[test]
    fn street_wire_and_literal_exceptions() {
        let rows = [row(0), row(1), row(2)];
        // Golden bytes also exercised by the Rangefind reader.
        let expected=b"RFPC\x03\x03\x13\0\x01u\x01S\x01C\x01T\x011\x012\x013\x03\0\x0202\x05\x01!A!B\x01\x01\0!x\0\0\0\0\x01Q\0\0\0\0\0\0\0\x01X\0\x02\x02\x02\x07\0\x02\x03";
        assert_eq!(encode_rows(&rows).unwrap(), expected);
        for (field, special) in [
            ("lat", json!(-0.0)),
            ("lon", json!(1e-8)),
            ("title", json!("other")),
            ("street", json!("Other")),
            ("source", json!("different")),
        ] {
            let mut changed = rows.clone();
            changed[0][field] = special;
            assert!(encode_rows(&changed).is_none());
        }
        let mut extra = Pages::new(
            &json!({"docPageSize":8,"streetPagesV3":true,"adaptiveDocPages":true}),
            false,
        )
        .unwrap();
        let mut doc = row(0);
        doc["aliases"] = json!(["alias"]);
        extra.add(&doc, None).unwrap();
        assert!(encode(&[extra.columns], &extra.fields, 1).is_none());
    }

    #[test]
    fn packed_ids_require_matching_source_and_lowercase_hex() {
        let mut doc = row(0);
        doc["id"] = json!("openaddresses-global/a/addresses/b/0123456789abcdef");
        doc["url"] = json!(format!("{OA_URL}a.json"));
        doc["source"] = json!(SOURCE);
        doc["category"] = json!("address");
        doc["type"] = json!("civic_address");
        assert_eq!(
            &encode_rows(std::slice::from_ref(&doc)).unwrap()[7..20],
            b"\x01\x01a\x01b\x01\x23\x45\x67\x89\xab\xcd\xef"
        );
        doc["id"] = json!("openaddresses-global/a/addresses/b/0123456789ABCDEF");
        assert_eq!(encode_rows(&[doc]).unwrap()[7], 0);
    }
}

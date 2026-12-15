use super::*;
use std::{fs, io::Read};

// Hand-built raw PBF for testing layouts rarely produced by Geofabrik.
// Field numbers below follow osmformat.proto and fileformat.proto.
fn length(n: usize) -> Vec<u8> {
    assert!(n < 16384);
    if n < 128 {
        vec![n as u8]
    } else {
        vec![n as u8 | 128, (n >> 7) as u8]
    }
}
fn field(tag: u8, bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![tag * 8 + 2];
    out.extend(length(bytes.len()));
    out.extend(bytes);
    out
}
fn blob(kind: &[u8], data: &[u8]) -> Vec<u8> {
    let body = field(1, data);
    let mut header = field(1, kind);
    header.push(24);
    header.extend(length(body.len()));
    let mut out = (header.len() as u32).to_be_bytes().to_vec();
    out.extend(header);
    out.extend(body);
    out
}
fn block(groups: &[Vec<u8>]) -> Vec<u8> {
    let strings = [
        "",
        "name",
        "Wall",
        "boundary",
        "administrative",
        "admin_level",
        "8",
        "Town",
        "outer",
        "name:fr",
        "Café",
        "Post",
    ];
    let table = strings
        .iter()
        .flat_map(|s| field(1, s.as_bytes()))
        .collect::<Vec<u8>>();
    let mut data = field(1, &table);
    for group in groups {
        data.extend(field(2, group));
    }
    blob(b"OSMData", &data)
}
fn fixture() -> Vec<u8> {
    // An untagged municipal ring (11) lies outside the interval of the
    // first and last way IDs. It is needed by the later relation (22).
    let ways = [
        field(3, &[8, 24, 66, 1, 2]),
        field(3, &[8, 11, 66, 5, 2, 2, 2, 2, 5]),
        field(3, &[8, 30, 18, 1, 1, 26, 1, 2, 66, 2, 10, 7]),
    ]
    .concat();
    // A dense node (5) named only via its French alias.
    let dense = field(2, &[10, 1, 10, 66, 1, 12, 74, 1, 12, 82, 3, 9, 10, 0]);
    let untagged = [
        field(1, &[8, 2, 64, 0, 72, 0]),
        field(1, &[8, 4, 64, 0, 72, 24]),
        field(1, &[8, 6, 64, 24, 72, 24]),
        field(1, &[8, 8, 64, 24, 72, 0]),
    ]
    .concat();
    // Node-only block with no primary name, category, or address tags.
    let node = field(1, &[8, 12, 18, 1, 9, 26, 1, 11, 64, 12, 72, 12]);
    let relation = field(
        4,
        &[
            8, 22, 18, 3, 1, 3, 5, 26, 3, 7, 4, 6, 66, 1, 8, 74, 1, 22, 82, 1, 1,
        ],
    );
    [
        blob(b"OSMHeader", &field(4, b"OsmSchema-V0.6")),
        block(&[ways, dense]),
        block(&[untagged]),
        blob(b"PrivateMetadata", b"abc"),
        block(&[node]),
        block(&[relation]),
    ]
    .concat()
}

#[test]
fn mixed_blocks_preserve_order_labels_and_boundary_members() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let pbf = tmp.path().join("mixed.pbf");
    fs::write(&pbf, fixture())?;
    let indexed = tmp.path().join("indexed.gz");
    let full = tmp.path().join("full.gz");
    assert_eq!(extract(&pbf, &indexed)?, 3);
    // Intentionally exhaust the offset budget and force full rescans.
    assert_eq!(extract_with_limit(&pbf, &full, 2)?, 3);
    let bytes = fs::read(&indexed)?;
    assert_eq!(bytes, fs::read(full)?);
    let mut body = String::new();
    flate2::read::GzDecoder::new(&bytes[..]).read_to_string(&mut body)?;
    let docs = body
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        docs.iter()
            .map(|d| d["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["way/30", "node/5", "node/6"]
    );
    assert_eq!(docs[1]["name"], "Café");
    assert_eq!(docs[2]["name"], "Post");
    assert!(docs.iter().all(|d| d["city"] == "Town"));
    assert!(extract(&pbf, &indexed).is_err());
    assert_eq!(fs::read(indexed)?, bytes);
    Ok(())
}

#[test]
fn selective_replay_skips_irrelevant_data_and_fails_on_missing_blocks() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let pbf = tmp.path().join("mixed.pbf");
    fs::write(&pbf, fixture())?;
    let mut blocks = blocks::Blocks::open(&pbf, 16)?;
    let mut decoded = 0;
    blocks.scan(
        true,
        |_| true,
        |block, info| {
            decoded += 1;
            for group in block.groups() {
                for way in group.ways() {
                    info.way(way.id());
                }
                info.nodes |=
                    group.nodes().next().is_some() || group.dense_nodes().next().is_some();
            }
            Ok(())
        },
    )?;
    assert_eq!(decoded, 4);
    let mut visits = 0;
    let boundary = BTreeSet::from([11]);
    blocks.scan(
        false,
        |info| info.boundary(&boundary),
        |_, _| {
            visits += 1;
            Ok(())
        },
    )?;
    assert_eq!(visits, 1);
    visits = 0;
    blocks.scan(
        false,
        |info| info.nodes,
        |_, _| {
            visits += 1;
            Ok(())
        },
    )?;
    assert_eq!(visits, 3);
    fs::write(&pbf, b"")?;
    assert!(blocks
        .scan(false, |info| info.nodes, |_, _| Ok(()))
        .is_err());
    Ok(())
}

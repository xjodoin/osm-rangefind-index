//! Reader/writer parity for mixed pages, including boundaries and duplicate
//! requests.
use anyhow::Result;
use rangefind::{engine::Engine, transport::FileTransport};
use serde_json::{json, Value};
use std::{fs, io::Write, rc::Rc};

#[test]
fn spatial_hydration_matches_logical_ids() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let input = tmp.path().join("rows");
    let mut f = fs::File::create(&input)?;
    for i in 0..239 {
        let lat = 45.0 + f64::from(i * 17 % 103) * 0.001;
        let mut doc = json!({"id":format!("node/{i}"),"lat":lat,"lon":-73.0,"geo_lat":lat,"geo_lon":-73.0,"name":format!("Location {i}"),"search_name":format!("Location {i}")});
        if i % 3 == 0 {
            doc["details"] = json!({"name":format!("Details {i}")});
        }
        if i == 157 {
            doc["lat"] = Value::Null;
            doc["geo_lat"] = Value::Null;
        }
        writeln!(f, "{doc}")?;
    }
    drop(f);
    let indexes: Vec<_> = (0..239)
        .rev()
        .chain([0, 96, 102, 103, 104, 199, 238, 157, 96])
        .map(|i| [i, 0])
        .collect();
    let mut outputs = Vec::new();
    for spatial in [false, true] {
        let dir = tmp.path().join(spatial.to_string());
        let config = json!({"docPageSize":8,"adaptiveDocPages":true,"mixedDocPages":true,"numericDocDeltas":true,"osmDocs":103,"spatialPagesV2":spatial});
        let m = rf_search::build(&input, &dir, &config)?;
        let open = || {
            Engine::open_blocking(
                Rc::new(FileTransport::new()),
                &format!("{}/", dir.display()),
                Default::default(),
            )
            .map_err(|e| anyhow::anyhow!("{e}"))
        };
        let reader = open()?;
        for (step, preview) in [true, false, true].into_iter().enumerate() {
            let result = reader
                .call_blocking(
                    "hydrateRows",
                    json!({"rows":indexes,"context":{"preview":preview}}),
                )
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            for (row, [index, _]) in result.as_array().unwrap().iter().zip(&indexes) {
                assert_eq!(row["id"], format!("node/{index}"));
                assert_eq!(row["index"], *index);
            }
            if spatial {
                assert_eq!(result, outputs[step]);
            } else {
                outputs.push(result);
            }
        }
        if spatial {
            let meta = &m["docs"]["pages"]["pointers"];
            let path = dir.join(meta["file"].as_str().unwrap());
            let mut table = fs::read(&path)?;
            table[meta["dataOffset"].as_u64().unwrap() as usize] ^= 1;
            fs::write(path, table)?;
            let e = open()?
                .call_blocking("hydrateRows", json!({"rows":[[0,0]]}))
                .unwrap_err();
            assert!(
                e.to_string()
                    .contains("Invalid Rangefind spatial page window"),
                "{e}"
            );
        }
    }
    Ok(())
}

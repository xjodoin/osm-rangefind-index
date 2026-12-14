use anyhow::Result;
use flate2::{read::MultiGzDecoder, write::GzEncoder, Compression};
use rf_addresses::{enrich, prepare};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
};
use tempfile::tempdir;

fn gzip(s: &str) -> Vec<u8> {
    let mut writer = GzEncoder::new(Vec::new(), Compression::fast());
    writer.write_all(s.as_bytes()).unwrap();
    writer.finish().unwrap()
}

fn decoded(path: &Path) -> String {
    let mut s = String::new();
    MultiGzDecoder::new(fs::File::open(path).unwrap())
        .read_to_string(&mut s)
        .unwrap();
    s
}

fn as_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn restores_javascript_batch_journal_and_reproduces_civic_and_postal_output() -> Result<()> {
    // Hashes computed by scripts/lib/address_sources.mjs (schema 3) and
    // scripts/address_enrichment_worker.mjs for this two-province fixture.
    let tmp = tempdir()?;
    let root = tmp.path();
    let dir = root.join("address-sources/openaddresses-global");
    let partial = dir.join("partitions.partial");
    fs::create_dir_all(&partial)?;
    let config = json!({"sources":[{"id":"openaddresses-global","name":"OpenAddresses","provider":"openaddresses-batch","apiUrl":"https://batch.example.test/api","tokenEnv":"OPENADDRESSES_TEST_TOKEN","refreshIntervalHours":168,"includeAddresses":true,"partition":{"mode":"spatial"}}]});
    let regions = vec![
        json!({"id":"quebec","bbox":[44,-80,63,-57],"countryCodes":["CA"],"subdivisionCodes":["CA-QC"]}),
        json!({"id":"ontario","bbox":[41,-96,57,-74],"countryCodes":["CA"],"subdivisionCodes":["CA-ON"]}),
    ];
    let source = json!({"snapshot":"57fbf61517555de77b62a573914fac3ec96657460db20bebada8c9448d298134","jobs":1,"bytes":42,"config":"d380650104ba8ca2e9423f1994e0f4ab89d63d3ccb48f0e2d3650f2df5a5ee59"});
    let catalog = json!({"identity":source,"checkedAt":"2020-01-01T00:00:00.000Z","entries":[{"source":"ca/qc/test","updated":1785700000000_i64,"layer":"addresses","name":"province","job":123,"output":{"output":true},"size":42}]});
    fs::write(dir.join("source.meta.json"), catalog.to_string())?;
    let record = json!({"id":"ca/qc/test/addresses/province/one","houseNumber":"214","street":"Rue Libersan","unit":"","city":"Sainte-Thérèse","district":"","state":"QC","postcode":"J7E 3X4","country":"CA","lat":45.64,"lon":-73.83,"url":"https://github.com/openaddresses/openaddresses/blob/master/sources/ca/qc/test.json","kind":"address"});
    let mut bytes = gzip(&format!("{record}\n"));
    let cutoff = bytes.len();
    bytes.extend_from_slice(b"uncommitted gzip data");
    fs::write(partial.join("quebec.jsonl.gz"), bytes)?;
    fs::write(partial.join("ontario.jsonl.gz"), b"unfinished")?;
    let journal = json!({
        "schemaVersion":3,"identity":"2127b329a973fcd4959088c93100a310f7083d866043132591bbe574d9f1d0f1",
        "source":source,"compression":"gzip","completed":["123:1785700000000"],
        "regions":{"quebec":1,"ontario":0},
        "stats":{"rowsRead":1,"normalized":1,"unmatched":0,"writes":1},
        "pending":{"id":"interrupted","offsets":{"quebec":cutoff,"ontario":0}}
    });
    let progress = partial.join("partitions.progress.json");
    let mut bad = journal.clone();
    bad["completed"] = json!(["unknown:0"]);
    fs::write(&progress, bad.to_string())?;
    assert!(prepare(root, &config, &regions).is_err());
    assert_eq!(as_json(&progress), bad);
    fs::write(&progress, journal.to_string())?;
    let prepared = prepare(root, &config, &regions)?;
    assert_eq!(
        prepared["regions"]["quebec"]["identity"],
        "6e92cf38d2991d1950ec94e10e759db13c9d6d220aba820c2cb5333e81be4609"
    );
    assert_eq!(prepared["regions"]["ontario"]["identity"], "");
    let parts = dir.join("partitions");
    assert_eq!(
        fs::metadata(parts.join("quebec.jsonl.gz"))?.len(),
        cutoff as u64
    );
    assert!(!parts.join("ontario.jsonl.gz").exists());
    assert!(!parts.join("partitions.progress.json").exists());
    assert_eq!(as_json(&parts.join("partitions.meta.json"))["batches"], 1);
    let meta = as_json(&parts.join("partitions.meta.json"));
    let mut inventory = json!({"regions":regions,"sources":config["sources"],"providers":{"openaddresses-global":{
        "meta":catalog,"partition":meta,"present":["quebec"]
    }}});
    assert_eq!(
        rf_addresses::inspect_cache(&inventory)?["openaddresses-global"]["reusable"],
        true
    );
    inventory["providers"]["openaddresses-global"]["present"] = json!([]);
    assert_eq!(
        rf_addresses::inspect_cache(&inventory)?["openaddresses-global"]["reusable"],
        false
    );
    let mut frozen = config.clone();
    frozen["reuseCached"] = json!(true);
    assert_eq!(prepare(root, &frozen, &regions)?, prepared);
    assert_eq!(as_json(&parts.join("partitions.meta.json")), meta);
    let osm = root.join("osm.gz");
    let out = root.join("out.gz");
    fs::write(&osm, gzip("{\"id\":\"osm/1\",\"name\":\"Quebec\"}\n"))?;
    let result = enrich(&osm, &out, &regions[0], &prepared)?;
    assert_eq!(result["docs"], 3);
    assert_eq!(
        format!("{:x}", Sha256::digest(decoded(&out))),
        "3e521253cb29ba138cbf5f0d9190aeaa7a2ea06ca3d2e485aa5979566d0e6779"
    );
    fs::write(&osm,gzip("{\"id\":\"osm/1\",\"house_number\":\"214\",\"street\":\"Rue Libersan\",\"city\":\"Sainte-Therese\"}\n"))?;
    let replay = enrich(&osm, &out, &regions[0], &prepared)?;
    if std::env::var("ADDRESS_CANDIDATE_CACHE").as_deref() != Ok("0") {
        assert_eq!(replay["candidateCache"], "hit");
    }
    assert_eq!(replay["osmDuplicates"], 1);
    assert_eq!(replay["docs"], 2);
    assert_eq!(replay["postalDocs"], 1);
    Ok(())
}

#[test]
fn zip_delimited_mapping_filters_overlaps_and_dateline() -> Result<()> {
    let tmp = tempdir()?;
    let root = tmp.path();
    let archive = root.join("postal.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&archive)?);
    zip.start_file("unused", zip::write::SimpleFileOptions::default())?;
    zip.write_all(b"ignored")?;
    zip.start_file("CA_full.txt", zip::write::SimpleFileOptions::default())?;
    zip.write_all("CA\tH2X1Y4\tMontréal\tQC\t45\t-74.5\nCA\tA1A1A1\tOntario\tON\t45\t-74.5\nFJ\t1800\tEast\t\t0\t179\nFJ\t1800\tWest\t\t0\t-179\nZZ\ttest\t\t\t-85\t0\n".as_bytes())?;
    zip.finish()?;
    let regions = vec![
        json!({"id":"qc","bbox":[44,-80,63,-57],"countryCodes":["ca"],"subdivisionCodes":["CA-QC"]}),
        json!({"id":"on","bbox":[41,-96,57,-74],"countryCodes":["CA"],"subdivisionCodes":["CA-ON"]}),
        json!({"id":"ny","bbox":[41,-96,57,-74],"countryCodes":["US"],"subdivisionCodes":["US-NY"]}),
        json!({"id":"dateline","bbox":[-20,170,20,-170]}),
    ];
    let sources = json!({"sources":[{"id":"postal","path":archive,"header":false,"archiveEntry":"CA_full.txt",
        "mapping":{"country":0,"postcode":1,"city":2,"state":3,"lat":4,"lon":5},"defaults":{"kind":"postal_code"},
        "delimiter":"\t","partition":{"mode":"spatial"}}]});
    let prepared = prepare(root, &sources, &regions)?;
    let meta = as_json(&root.join("address-sources/postal/partitions/partitions.meta.json"));
    assert_eq!(meta["regions"], json!({"qc":1,"on":1,"ny":0,"dateline":2}));
    assert_eq!(meta["unmatched"], 1);
    assert_eq!(prepared, prepare(root, &sources, &regions)?);
    let base = root.join("base");
    fs::write(&base, b"")?;
    let out = root.join("out.gz");
    enrich(&base, &out, &regions[0], &prepared)?;
    let doc: Value = serde_json::from_str(&decoded(&out))?;
    assert_eq!(doc["name"], "H2X 1Y4, Montréal");
    Ok(())
}

#[test]
fn civic_priority_csv_quotes_and_shared_postal_centroid() -> Result<()> {
    let tmp = tempdir()?;
    let root = tmp.path();
    let path = root.join("city.csv");
    fs::write(&path,"id,number,street,city,state,postal,lat,lon\n1,42,\"Main, St\",Laval,QC,H1A1A1,45.4,-73.8\n2,42,\"Main, St\",Laval,QC,H1A1A1,45.4,-73.8\n3,8,Mill,Montreal,QC,H1A1A1,45.6,-73.4\n4,72,Main,Ottawa,ON,K1A0B1,46,-74\n")?;
    let config = json!({"sources":[
        {"id":"city","name":"City","path":path,"defaults":{"country":"CA"},"license":"Test","website":"https://example.org/",
         "mapping":{"id":"id","houseNumber":"number","street":"street","city":"city","state":"state","postcode":"postal","lat":"lat","lon":"lon"},
         "partition":{"field":"state","regions":{"qc":"qc"}}},
        {"id":"external","path":path,"appliesTo":{"excludeGroups":["canada"]},"mapping":{}}
    ]});
    let region = json!({"id":"qc","groups":["canada"]});
    let prepared = prepare(root, &config, std::slice::from_ref(&region))?;
    let base = root.join("osm");
    fs::write(&base, b"")?;
    let out = root.join("all.gz");
    let result = enrich(&base, &out, &region, &prepared)?;
    assert_eq!(
        result["additionalSources"],
        json!([{"source":"City","url":"https://example.org/","license":"Test"}])
    );
    assert_eq!(result["sourceDuplicates"], 1);
    assert_eq!(result["invalid"], 1);
    let docs = decoded(&out)
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(docs.len(), 3);
    assert_eq!(docs[0]["street"], "Main, St");
    assert_eq!(docs[2]["sample_count"], 2);
    assert_eq!(docs[2]["lat"], 45.5);
    assert_eq!(docs[2]["lon"], -73.6);
    assert_eq!(docs[2]["aliases"], json!(["H1A 1A1, Montreal"]));
    let previous = fs::read(&out)?;
    fs::write(&base, [31, 139, 8, 9])?;
    assert!(enrich(&base, &out, &region, &prepared).is_err());
    assert_eq!(fs::read(out)?, previous);
    Ok(())
}

#[test]
fn authenticated_job_retry_does_not_duplicate_completed_batches() -> Result<()> {
    use std::{net::TcpListener, thread, time::Duration};
    let tmp = tempdir()?;
    let root = tmp.path();
    let service = TcpListener::bind("127.0.0.1:0")?;
    let api = format!("http://{}/api", service.local_addr()?);
    let token_env = "RF_ADDRESS_TEST_MOCK_TOKEN";
    std::env::set_var(token_env, "synthetic-test");
    let config = json!({"sources":[{"id":"oa","provider":"openaddresses-batch","tokenEnv":token_env,"apiUrl":api,
      "partitionConcurrency":1,"downloadAttempts":2,"refreshIntervalHours":0,"partition":{"mode":"spatial"}}]});
    let regions = [json!({"id":"monaco","bbox":[43.,7.,44.,8.]})];
    let server = thread::spawn(move || {
        let jobs = json!([{"source":"mc/a","layer":"addresses","name":"city","job":1,"output":{"output":true}},
                        {"source":"mc/b","layer":"addresses","name":"city","job":2,"output":{"output":true}}]);
        let mut requests = vec![];
        for i in 0..5 {
            let (mut stream, _) = service.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut received = vec![];
            let mut chunk = [0; 1024];
            while !received.windows(4).any(|part| part == b"\r\n\r\n") {
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0);
                received.extend_from_slice(&chunk[..n]);
            }
            let request = String::from_utf8(received).unwrap();
            let path = request
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            requests.push(path.to_owned());
            let mut body = if path.ends_with("/data?layer=addresses") {
                assert!(!request.to_lowercase().contains("authorization:"));
                jobs.to_string().into_bytes()
            } else {
                assert!(request
                    .to_lowercase()
                    .contains("authorization: bearer synthetic-test"));
                gzip(&format!(
                    "{}\n",
                    json!({"geometry":{"type":"Point","coordinates":[7.4,43.7]},
                    "properties":{"hash":"one","street":"Market","number":if i==1{"1"}else{"2"}}})
                ))
            };
            // Fail after the first batch has committed. A retry must not append
            // the incomplete fragment or download the completed first job.
            if (2..4).contains(&i) {
                body.truncate(body.len() - 5)
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(&body).unwrap();
        }
        requests
    });
    assert!(prepare(root, &config, &regions).is_err());
    let source = root.join("address-sources/oa");
    let progress = as_json(&source.join("partitions.partial/partitions.progress.json"));
    assert_eq!(progress["completed"], json!(["1:0"]));
    let prepared = prepare(root, &config, &regions)?;
    std::env::remove_var(token_env);
    let requests = server.join().unwrap();
    assert_eq!(requests[0], "/api/data?layer=addresses");
    assert_eq!(requests[1], "/api/job/1/output/source.geojson.gz");
    assert!(requests[2..]
        .iter()
        .all(|p| p == "/api/job/2/output/source.geojson.gz"));
    assert!(!prepared.to_string().contains("synthetic-test"));
    assert!(!fs::read_to_string(source.join("source.meta.json"))?.contains("synthetic-test"));
    let data = decoded(&source.join("partitions/monaco.jsonl.gz"));
    let records: Vec<Value> = data
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["houseNumber"], "1");
    assert_eq!(records[1]["houseNumber"], "2");
    assert_eq!(
        records[1]["url"],
        "https://github.com/openaddresses/openaddresses/blob/master/sources/mc/b.json"
    );
    Ok(())
}

#[test]
fn cancellation_preserves_the_last_partition_and_corpus() -> Result<()> {
    use rf_addresses::{enrich_with_control, prepare_with_control};
    let tmp = tempdir()?;
    let root = tmp.path();
    let source = root.join("data.csv");
    // Position a multibyte character directly across a reader buffer boundary.
    let key = format!("{}é", "a".repeat(8191));
    fs::write(&source, format!("{key},45,-73\n"))?;
    let sources = json!({"sources":[{"id":"test","path":source,"header":false,"defaults":{"kind":"postal_code"},
        "mapping":{"postcode":0,"lat":1,"lon":2},"partition":{"mode":"spatial"}}]});
    let regions = [json!({"id":"qc","bbox":[44,-80,63,-57]})];
    let prepared = prepare(root, &sources, &regions)?;
    let partition = root.join("address-sources/test/partitions/qc.jsonl.gz");
    let original = fs::read(&partition)?;
    let row: Value = serde_json::from_str(&decoded(&partition))?;
    assert_eq!(row["postcode"], key.to_uppercase());
    fs::write(&source, b"H1A 1A1,46,-73\n")?;
    let partial = root.join("address-sources/test/partitions.partial");
    assert!(prepare_with_control(root, &sources, &regions, &|| partial.exists()).is_err());
    assert!(!partial.exists());
    assert_eq!(fs::read(&partition)?, original);
    let base = root.join("base");
    let output = root.join("output.gz");
    fs::write(&base, b"{\"name\":\"one\"}\n")?;
    fs::write(&output, b"old data")?;
    let stage = root.join(".rf-address-enrichment.partial");
    fs::create_dir(&stage)?;
    fs::write(stage.join("stale"), b"interrupted")?;
    assert!(
        enrich_with_control(&base, &output, &regions[0], &prepared, &|| stage.is_dir()
            && !stage.join("stale").exists())
        .is_err()
    );
    assert!(!stage.exists());
    assert_eq!(fs::read(output)?, b"old data");
    Ok(())
}

#[test]
fn providers_without_version_headers_rebuild_after_same_length_changes() -> Result<()> {
    use std::{net::TcpListener, thread, time::Duration};
    let tmp = tempdir()?;
    let root = tmp.path();
    let service = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/post.csv", service.local_addr()?);
    let mut config = json!({"sources":[{"id":"postal","url":url,"header":false,"defaults":{"kind":"postal_code"},
        "mapping":{"postcode":0,"lat":1,"lon":2},"partition":{"mode":"spatial"}}]});
    let regions = [json!({"id":"qc","bbox":[44,-80,63,-57]})];
    let server = thread::spawn(move || {
        for i in 0..3 {
            let (mut stream, _) = service.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut reader = std::io::BufReader::new(&stream);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                assert!(std::io::BufRead::read_line(&mut reader, &mut request).unwrap() > 0);
            }
            if i == 1 {
                assert!(request.starts_with("HEAD "));
                write!(
                    stream,
                    "HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            } else {
                let body = format!("H1A 1A{i},45,-73\n");
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        }
    });
    let first = prepare(root, &config, &regions)?;
    let second = prepare(root, &config, &regions)?;
    assert_ne!(
        first["regions"]["qc"]["identity"],
        second["regions"]["qc"]["identity"]
    );
    server.join().unwrap();
    config["reuseCached"] = json!(true);
    let replay = prepare(root, &config, &regions)?;
    assert_eq!(replay, second);
    let path = root.join("address-sources/postal/partitions/qc.jsonl.gz");
    assert!(decoded(&path).contains("H1A 1A2"));
    Ok(())
}

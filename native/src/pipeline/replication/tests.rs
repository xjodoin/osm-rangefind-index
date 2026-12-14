use super::*;

#[test]
#[ignore = "needs dated Geofabrik PBF fixtures and network access"]
fn live_delta() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let client = Client::builder()
        .timeout(Duration::from_secs(120))
        .user_agent("osm-rangefind-index/0.1")
        .build()?;
    let url = std::env::var("PBF_URL")?;
    ensure!(
        url.starts_with("https://download.geofabrik.de/"),
        "expected Geofabrik URL"
    );
    let seed = PathBuf::from(std::env::var("PBF_SEED")?);
    let response = client.head(&url).send()?.error_for_status()?;
    let input = Input {
        path: dir.path().join("source.osm.pbf"),
        key: digest(&json!([
            url,
            response.headers()[LAST_MODIFIED].to_str()?,
            response.headers()[CONTENT_LENGTH]
                .to_str()?
                .parse::<u64>()?,
            response.headers()[ETAG].to_str()?
        ])),
        size: response.headers()[CONTENT_LENGTH].to_str()?.parse()?,
        modified: response.headers()[LAST_MODIFIED].to_str()?.to_owned(),
        url: Some(url),
    };
    let start = Instant::now();
    let attempt = delta(&input, &client, &seed, &running);
    let elapsed = start.elapsed();
    if std::env::var_os("PBF_EXPECT_MISS").is_some() {
        let reason = attempt.unwrap_err().to_string();
        ensure!(reason.contains("insufficient matching bytes"), reason);
        ensure!(!input.path.exists(), "installed an unverified PBF");
        eprintln!("miss after {elapsed:?}: {reason}");
        return Ok(());
    }
    let n = attempt?;
    eprintln!("downloaded {n} bytes in {elapsed:?}");
    let expected = fs::read(std::env::var("PBF_EXPECTED")?)?;
    ensure!(fs::read(&input.path)? == expected, "result differs");
    fs::remove_file(&input.path)?;
    let start = Instant::now();
    input.acquire(&client, &Budget::default(), 0, &running)?;
    eprintln!("full transfer in {:?}", start.elapsed());
    ensure!(fs::read(&input.path)? == expected, "full PBF differs");
    Ok(())
}

#[test]
fn probes_tolerate_shifted_blocks_and_truncated_seeds() {
    let mut data = vec![1; 1200];
    data.extend_from_slice(&[2; SAMPLE]);
    data.resize(1200 + STEP, 3);
    data.extend_from_slice(&[4; SAMPLE]);
    let probes = [[2; SAMPLE], [4; SAMPLE]].concat();
    assert_eq!(plan(&data, 0, &probes), [Some(1200)]);
    assert_eq!(plan(&data[..500], 0, &probes), [None]);
    assert_eq!(plan(&[], STEP, &probes), [None]);
}

#[test]
fn only_verified_deltas_replace_inputs() -> Result<()> {
    use std::{io::BufRead, net::TcpListener};
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("pbf-seeds");
    fs::create_dir_all(&dir)?;
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()?;
    let source = tmp.path().join("source.osm.pbf");
    let seed = Seed {
        dir,
        name: "r.seed".into(),
        max: MAX,
    };
    let path = seed.dir.join(&seed.name);
    let size = STEP * 6 + 3;
    let new: Vec<_> = (0..size).map(|i| (i / STEP) as u8).collect();
    for stale in [false, true] {
        let server = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/pbf", server.local_addr()?);
        let modified = "Sun, 13 Dec 2026 01:00:00 GMT";
        let key = digest(&json!([url, modified, size, ""]));
        let input = Input {
            path: source.clone(),
            key: key.clone(),
            modified: modified.into(),
            size: size as u64,
            url: Some(url),
        };
        let mut old = new.clone();
        old[137] = 27;
        if stale {
            old[STEP + 80] = 39;
        }
        fs::write(&path, &old)?;
        fs::write(&source, b"prior")?;
        save(&source.with_extension("identity"), &json!("prior"))?;
        std::thread::scope(|scope| -> Result<()> {
            let worker=scope.spawn(||->Result<()> {
                server.set_nonblocking(true)?;
                let timeout=Instant::now()+Duration::from_secs(5);
                for i in 0..if stale{4}else{3} {
                    let mut stream=loop {
                        match server.accept(){
                            Ok((stream,_))=>break stream,
                            Err(e) if e.kind()==std::io::ErrorKind::WouldBlock && Instant::now()<timeout=>std::thread::sleep(Duration::from_millis(1)),
                            Err(e)=>return Err(e.into())
                        }
                    };
                    stream.set_nonblocking(false)?;
                    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                    let mut request=String::new();
                    for line in BufReader::new(&stream).lines(){
                        let line=line?;
                        if line.is_empty(){break}
                        request.push_str(&format!("{}\n",line.to_ascii_lowercase()));
                    }
                    match i{
                        1=>{
                            assert!(request.starts_with("get /pbf.md5"));
                            write!(stream,"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{:x} pbf\n",md5::Md5::digest(&new))?;
                        }
                        3=>{
                            // Interior disagreement survived probes but the
                            // checksum stopped it before publication.
                            assert_eq!(fs::read(&source)?,b"prior");
                            assert_eq!(read(&source.with_extension("identity"))?,"prior");
                            assert!(!request.contains("range:"));
                            write!(stream,"HTTP/1.1 200 OK\r\nLast-Modified: {modified}\r\nConnection: close\r\n\r\n")?;
                            stream.write_all(&new)?;
                        }
                        _=>{
                            let ranges=request.lines().find_map(|line|line.strip_prefix("range: bytes=")).unwrap();
                            write!(stream,"HTTP/1.1 206 Partial Content\r\nLast-Modified: {modified}\r\nContent-Type: multipart/byteranges; boundary=\"test\"\r\nConnection: close\r\n\r\n")?;
                            for range in ranges.split(','){
                                let (start,end)=range.split_once('-').unwrap();
                                write!(stream,"\r\n--test\r\nContent-Range: bytes {start}-{end}/{size}\r\n\r\n")?;
                                stream.write_all(&new[start.parse::<usize>()?..=end.parse::<usize>()?])?;
                            }
                            write!(stream,"\r\n--test--\r\n")?;
                        }
                    }
                }
                Ok(())
            });
            seed.acquire(&input, &client, &Budget::default(), 0, &running)?;
            worker.join().unwrap()
        })?;
        assert_eq!(fs::read(&source)?, new);
        assert_eq!(read(&source.with_extension("identity"))?, key);
        fs::remove_file(&source)?;
        fs::remove_file(&path)?;
    }
    Ok(())
}

#[test]
fn trim_prunes_only_private_files_and_reclaims_on_disk_pressure() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    for name in ["old.seed", "ok.seed", "big.seed", "mine"] {
        fs::write(
            dir.join(name),
            if name == "big.seed" { "1234" } else { "1" },
        )?;
    }
    trim(
        dir,
        &HashSet::from(["big.seed".into(), "ok.seed".into()]),
        2,
    )?;
    assert!(dir.join("ok.seed").exists());
    assert!(!dir.join("old.seed").exists() && !dir.join("big.seed").exists());
    purge(dir)?;
    assert!(!dir.join("ok.seed").exists());
    assert!(dir.join("mine").exists());
    Ok(())
}

#[test]
fn rejects_truncated_or_mislabeled_parts() {
    let data = b"--X\r\nContent-Range: bytes 1-2/3\r\n\r\nab\r\n--X--";
    let ranges = std::iter::once(1..3).collect::<Vec<_>>();
    assert!(multipart(data, "X", &ranges, 4).is_err());
    assert!(multipart(&data[..data.len() - 1], "X", &ranges, 3).is_err());
    assert!(multipart(data, "X", &ranges, 3).is_ok());
}

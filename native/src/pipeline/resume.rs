//! An interrupted PBF is never a checkpoint by itself. Only append to our
//! own partial file, validate the byte range and verify the complete extract
//! against Geofabrik's checksum before normal atomic publication.
use super::*;
use reqwest::header::{CONTENT_RANGE, RANGE};

impl Input {
    pub(super) fn checksum(&self, client: &Client, url: &str) -> Result<String> {
        let mut checksum = String::new();
        client
            .get(format!("{url}.md5"))
            .timeout(Duration::from_secs(45))
            .send()?
            .error_for_status()?
            .take(512)
            .read_to_string(&mut checksum)?;
        let expected = checksum.split_whitespace().next().unwrap_or("");
        ensure!(
            expected.len() == 32 && expected.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid PBF checksum"
        );
        Ok(expected.to_owned())
    }

    pub(super) fn resume_path(&self) -> PathBuf {
        self.path.with_extension("resume")
    }

    pub(super) fn resume(
        &self,
        client: &Client,
        url: &str,
        check: &impl Fn() -> Result<()>,
    ) -> Result<bool> {
        let path = self.resume_path();
        if !path.try_exists()? {
            return Ok(false);
        }
        let meta = path.symlink_metadata()?;
        ensure!(meta.is_file(), "invalid partial download");
        #[cfg(unix)]
        ensure!(
            std::os::unix::fs::MetadataExt::nlink(&meta) == 1,
            "linked partial download"
        );
        let partial = tempfile::TempPath::try_from_path(path)?;
        let start = meta.len();
        if start == 0 || start >= self.size {
            return Ok(false);
        }
        let expected = self.checksum(client, url)?;
        check()?;
        let mut response = client
            .get(url)
            .header(RANGE, format!("bytes={start}-"))
            .send()?
            .error_for_status()?;
        let range = format!("bytes {start}-{}/{}", self.size - 1, self.size);
        if response.status() != reqwest::StatusCode::PARTIAL_CONTENT
            || response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                != Some(range.as_str())
            || (!self.modified.is_empty()
                && response
                    .headers()
                    .get(LAST_MODIFIED)
                    .and_then(|v| v.to_str().ok())
                    != Some(&self.modified))
        {
            return Ok(false);
        }
        let mut file = File::options().read(true).append(true).open(&partial)?;
        let mut md5 = md5::Md5::new();
        let mut buf = vec![0; 512 * 1024];
        loop {
            check()?;
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            md5.update(&buf[..n]);
        }
        let k = self
            .path
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy();
        eprintln!("[{}] resuming {k} at {start} of {} bytes", now(), self.size);
        let mut received = start;
        loop {
            if let Err(e) = check() {
                partial.keep()?;
                return Err(e);
            }
            let n = response.read(&mut buf)?;
            if n == 0 {
                break;
            }
            received += n as u64;
            ensure!(received <= self.size, "oversized PBF range");
            md5.update(&buf[..n]);
            file.write_all(&buf[..n])?;
        }
        ensure!(
            received == self.size && file.metadata()?.len() == self.size,
            "short PBF range"
        );
        ensure!(
            expected.eq_ignore_ascii_case(&hex::encode(md5.finalize())),
            "resumed checksum mismatch"
        );
        file.sync_all()?;
        drop(file);
        partial.persist(&self.path)?;
        eprintln!("[{}] verified resumed download {k}", now());
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn resumes_only_verified_ranges() -> Result<()> {
        let server = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/pbf", server.local_addr()?);
        let tmp = tempfile::tempdir()?;
        let input = Input {
            path: tmp.path().join("source.osm.pbf"),
            key: "verified".into(),
            modified: String::new(),
            url: Some(url.clone()),
            size: 4,
        };
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()?;
        std::thread::scope(|scope| -> Result<()> {
            let mock = scope.spawn(move || -> Result<()> {
                for i in 0..4 {
                    let (mut stream,_)=server.accept()?;
                    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                    let mut buf=[0u8;4096];
                    let n = stream.read(&mut buf)?;
                    let req=String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    if i%2==0 {
                        assert!(req.contains("get /pbf.md5"));
                        write!(stream,"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\ne2fc714c4727ee9395f324cd2e7f331f  pbf\n")?;
                    } else {
                        assert!(req.contains("range: bytes=2-"));
                        write!(stream,"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-3/4\r\nConnection: close\r\n\r\ncd")?;
                    }
                }
                Ok(())
            });
            fs::write(input.resume_path(), "zz")?;
            assert!(input.resume(&client, &url, &running).is_err());
            assert!(!input.path.exists() && !input.resume_path().exists());
            fs::write(input.resume_path(), "ab")?;
            input.acquire(&client, &Budget::default(), 0, &running)?;
            mock.join().unwrap()?;
            assert_eq!(fs::read(&input.path)?, b"abcd");
            assert_eq!(read(&input.path.with_extension("identity"))?, "verified");
            assert!(!input.resume_path().exists());
            Ok(())
        })
    }
}

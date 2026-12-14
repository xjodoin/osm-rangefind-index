use crate::{
    canonical, config_hash, file_sha, hash, item, list, now, project, read_meta, scalar, write_meta,
};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use reqwest::{
    blocking::{Client, Response},
    redirect::Policy,
    Url,
};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufReader, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::NamedTempFile;

pub(crate) fn client(source: &Value) -> Result<Client> {
    let idle_ms = source["downloadIdleTimeoutMs"]
        .as_u64()
        .unwrap_or(120_000)
        .max(10_000);
    // reqwest's blocking reader applies the timeout to individual reads.
    // Refuse TLS downgrades, and let reqwest strip credentials across hosts.
    Ok(Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_millis(idle_ms))
        .redirect(Policy::custom(|attempt| {
            if attempt.previous().len() >= 10
                || (attempt.url().scheme() != "https"
                    && attempt.previous().iter().any(|url| url.scheme() == "https"))
            {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }))
        .build()?)
}

fn source_path(s: &Value) -> Result<Option<PathBuf>> {
    if !item(&s["path"]).is_empty() {
        return Ok(Some(PathBuf::from(item(&s["path"]))));
    }
    let raw = item(&s["url"]);
    if !raw.contains("://") {
        return Ok(Some(PathBuf::from(raw)));
    }
    let u = Url::parse(raw)?;
    match u.scheme() {
        "file" => Ok(Some(u.to_file_path().ok().context("Invalid file URL")?)),
        "https" | "http" => Ok(None),
        _ => anyhow::bail!("Unsupported address source URL scheme"),
    }
}

fn remote_identity(resp: &Response, config: &str) -> Value {
    let header = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim()
    };
    json!({"etag":header("etag"),"lastModified":header("last-modified"),
        "bytes":header("content-length").parse::<u64>().unwrap_or(0),"config":config})
}
fn same(a: &Value, b: &Value) -> bool {
    if a["config"] != b["config"] {
        return false;
    }
    if !item(&a["etag"]).is_empty() && !item(&b["etag"]).is_empty() {
        return a["etag"] == b["etag"];
    }
    !item(&a["lastModified"]).is_empty()
        && a["lastModified"] == b["lastModified"]
        && (a["bytes"] == 0 || b["bytes"] == 0 || a["bytes"] == b["bytes"])
}

fn fetch_file(
    s: &mut Value,
    dir: &Path,
    client: &Client,
    frozen: bool,
    stop: crate::Control,
) -> Result<()> {
    let config = config_hash(s);
    if let Some(path) = source_path(s)? {
        let path = fs::canonicalize(path)?;
        ensure!(path.is_file(), "Configured address source is not a file");
        s["identity"] =
            json!({"sha256":file_sha(&path)?,"config":config,"bytes":path.metadata()?.len()});
        s["path"] = json!(path);
        return Ok(());
    }
    let url = Url::parse(item(&s["url"]))?;
    let ext = Path::new(url.path())
        .extension()
        .and_then(|x| x.to_str())
        .filter(|x| x.len() <= 7 && x.bytes().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("data");
    let path = dir.join(format!("source.{ext}"));
    let meta = dir.join("source.meta.json");
    let prior = read_meta(&meta)?;
    let cached = &prior["identity"];
    let usable = path.is_file()
        && cached["config"] == config
        && prior["localBytes"]
            .as_u64()
            .is_none_or(|n| path.metadata().is_ok_and(|m| m.len() == n));
    s["path"] = json!(path);
    if usable {
        if frozen {
            s["identity"] = cached.clone();
            return Ok(());
        }
        if let Ok(resp) = client.head(url.clone()).send() {
            if resp.status().is_success() && same(cached, &remote_identity(&resp, &config)) {
                s["identity"] = cached.clone();
                return Ok(());
            }
        }
    }
    let mut resp = client.get(url).send().map_err(|e| e.without_url())?;
    ensure!(
        resp.status().is_success(),
        "Address file GET failed ({})",
        resp.status()
    );
    let mut identity = remote_identity(&resp, &config);
    if usable && same(cached, &identity) {
        s["identity"] = cached.clone();
        return Ok(());
    }
    let mut tmp = NamedTempFile::new_in(dir)?;
    let mut bytes = 0u64;
    let mut buffer = vec![0u8; 128 * 1024];
    loop {
        crate::check(stop)?;
        let n = resp.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        tmp.write_all(&buffer[..n])?;
        bytes += n as u64;
    }
    ensure!(
        bytes > 0
            && identity["bytes"]
                .as_u64()
                .is_none_or(|n| n == 0 || n == bytes),
        "Incomplete address file"
    );
    tmp.as_file().sync_all()?;
    // Without remote validators, two different snapshots can have the same
    // content length. Include a digest before deciding to reuse partitions.
    if item(&identity["etag"]).is_empty() && item(&identity["lastModified"]).is_empty() {
        identity["sha256"] = json!(file_sha(tmp.path())?);
    }
    if meta.exists() {
        fs::remove_file(&meta)?;
    }
    tmp.persist(&path)?;
    write_meta(
        &meta,
        &json!({"id":s["id"],"url":s["url"],"identity":identity,"localBytes":bytes,"downloadedAt":now()}),
    )?;
    s["identity"] = identity;
    Ok(())
}

pub(crate) fn batch_identity(jobs: &[Value], config: &str) -> Value {
    let rows = jobs
        .iter()
        .map(|job| {
            project(
                job,
                vec!["source", "layer", "name", "job", "updated", "size"],
            )
        })
        .collect::<Vec<_>>();
    let size: f64 = jobs
        .iter()
        .map(|j| scalar(&j["size"]).parse::<f64>().unwrap_or(0.).max(0.))
        .sum();
    json!({"snapshot":hash(format!("[{}]",rows.join(","))),"jobs":jobs.len(),"bytes":size as u64,"config":config})
}
fn fresh(prior: &Value, interval: f64) -> bool {
    if interval <= 0.0 {
        return false;
    }
    let value = prior.get("checkedAt").unwrap_or(&prior["downloadedAt"]);
    DateTime::parse_from_rfc3339(item(value)).is_ok_and(|d| {
        ((Utc::now().timestamp_millis() - d.timestamp_millis()) as f64) < interval * 3_600_000.0
    })
}

pub(crate) fn job_id(entry: &Value) -> String {
    let updated = scalar(&entry["updated"]);
    format!(
        "{}:{}",
        scalar(&entry["job"]),
        if updated.is_empty() { "0" } else { &updated }
    )
}

pub(crate) fn fetch(
    s: &mut Value,
    dir: &Path,
    client: &Client,
    frozen: bool,
    stop: crate::Control,
) -> Result<Vec<Value>> {
    if s["provider"] != "openaddresses-batch" {
        fetch_file(s, dir, client, frozen, stop)?;
        return Ok(vec![]);
    }
    let config = config_hash(s);
    let meta = dir.join("source.meta.json");
    let prior = read_meta(&meta)?;
    let progress = read_meta(&dir.join("partitions.partial/partitions.progress.json"))?;
    let resume = !list(&progress["completed"]).is_empty()
        && progress["source"]["snapshot"] == prior["identity"]["snapshot"]
        && progress["source"]["config"] == config;
    let cache = !list(&prior["entries"]).is_empty()
        && (resume || frozen || fresh(&prior, s["refreshIntervalHours"].as_f64().unwrap_or(168.0)));
    let jobs = if cache {
        list(&prior["entries"]).to_vec()
    } else {
        let url = format!("{}/data?layer=addresses", item(&s["apiUrl"]));
        let resp = client.get(url).send().map_err(|e| e.without_url())?;
        ensure!(
            resp.status().is_success(),
            "OpenAddresses catalog failed ({})",
            resp.status()
        );
        let mut jobs: Vec<Value> = serde_json::from_reader(BufReader::new(resp))?;
        jobs.retain(|j| {
            !matches!(j["output"]["output"], Value::Null | Value::Bool(false))
                && !scalar(&j["job"]).is_empty()
                && !item(&j["source"]).is_empty()
                && j["layer"] == "addresses"
        });
        // The catalog may contain expiring URLs. Cache only the stable
        // job metadata used for snapshot identity and source attribution.
        for job in &mut jobs {
            job.as_object_mut()
                .context("Invalid address job")?
                .retain(|name, _| {
                    matches!(
                        name.as_str(),
                        "source" | "layer" | "name" | "job" | "updated" | "size"
                    )
                });
        }
        jobs.sort_by(|a, b| {
            item(&a["source"])
                .cmp(item(&b["source"]))
                .then_with(|| item(&a["name"]).cmp(item(&b["name"])))
                .then_with(|| a["job"].as_u64().cmp(&b["job"].as_u64()))
        });
        jobs
    };
    ensure!(
        !jobs.is_empty(),
        "OpenAddresses catalog contains no address jobs"
    );
    let identity = batch_identity(&jobs, &config);
    if resume {
        ensure!(
            canonical(&identity) == canonical(&progress["source"]),
            "Refusing to discard an incompatible in-flight job snapshot"
        );
    }
    if !cache {
        write_meta(
            &meta,
            &json!({"id":s["id"],"provider":s["provider"],"apiUrl":s["apiUrl"],
            "identity":identity,"checkedAt":now(),"entries":jobs}),
        )?;
    }
    s["identity"] = identity;
    Ok(jobs)
}

pub(crate) fn job_stream(s: &Value, entry: &Value, http: &Client) -> Result<Response> {
    let name = item(&s["tokenEnv"]);
    let token = std::env::var(name).with_context(|| format!("Missing {name} for OpenAddresses"))?;
    ensure!(!token.trim().is_empty(), "Missing {name} for OpenAddresses");
    let job = scalar(&entry["job"]);
    ensure!(
        !job.is_empty() && job.bytes().all(|b| b.is_ascii_digit()),
        "Invalid OpenAddresses job"
    );
    let url = Url::parse(&format!(
        "{}/job/{job}/output/source.geojson.gz",
        item(&s["apiUrl"])
    ))?;
    ensure!(
        url.scheme() == "https"
            || matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")),
        "Secure OpenAddresses endpoint required"
    );
    let response = http
        .get(url)
        .bearer_auth(token.trim())
        .send()
        .map_err(|e| e.without_url())?;
    ensure!(
        response.status().is_success(),
        "OpenAddresses job {job} returned {}",
        response.status()
    );
    Ok(response)
}

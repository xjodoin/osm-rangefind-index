//! Exercise the status page in a browser with a static fixture, without a
//! package manager, external web server or access to the deployed index.
use anyhow::{ensure, Result};
use std::{fs, process::Command};

#[test]
#[ignore = "requires Chrome or Chromium (STATUS_BROWSER)"]
fn status_renders_compact_and_accessible_counts() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let page = tmp.path().join("status.html");
    let fixture = r#"<script>
    window.fetch = async () => ({ok:true,json:async()=>({
      index:{phase:"building",refreshedShards:285,uploadedShards:286,refreshPercent:91,acquiredRegions:310,totalRegions:310,acquisitionPercent:100,
        publishedShards:310,publicationPercent:100,publishedDocuments:846996476},
      run:{status:"running",currentRegion:"utah"},
      roadIndexes:{enabled:true,catalogEntries:927,total:927,uploaded:927,unavailable:0}
    })});
    window.addEventListener("load", () => {
      const documents = document.getElementById("documents");
      const roads = document.getElementById("roads");
      const exact = new Intl.NumberFormat().format(846996476) + " documents live";
      const compact = new Intl.NumberFormat(undefined, {notation:"compact", maximumFractionDigits:1}).format(846996476);
      if (documents.textContent === compact && documents.title === exact &&
          documents.getAttribute("aria-label") === exact && roads.textContent === "927/927" &&
          document.getElementById("progress").style.width === "91%" &&
          document.getElementById("published-detail").textContent === "285 refreshed · 286 uploaded" &&
          document.getElementById("run-status").textContent.includes("utah") &&
          roads.title === "927 of 927 road graphs") document.body.dataset.verified = "yes";
    });
    "#;
    // Drop external styles, icons and font preloads. Only the embedded
    // renderer and the local JSON fixture are needed for this assertion.
    let html = include_str!("../../public/index.html")
        .lines()
        .filter(|line| !line.trim_start().starts_with("<link "))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&page, html.replacen("<script>", fixture, 1))?;
    let run =
        Command::new(std::env::var_os("STATUS_BROWSER").unwrap_or_else(|| "google-chrome".into()))
            .args([
                "--headless",
                "--disable-background-networking",
                "--no-first-run",
                "--disable-gpu",
                "--dump-dom",
            ])
            .arg(format!(
                "--user-data-dir={}",
                tmp.path().join("profile").display()
            ))
            .arg(format!("file://{}", page.display()))
            .output()?;
    ensure!(
        run.status.success(),
        "browser failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    ensure!(
        String::from_utf8(run.stdout)?.contains(r#"<body data-verified="yes">"#),
        "unexpected status metrics"
    );
    Ok(())
}

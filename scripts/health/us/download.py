"""Resolve the latest public releases, exclusively from the official CMS hosts."""

from urllib.parse import urlparse
from pathlib import Path
import hashlib, json, re, requests, sys

ROOT = Path("inputs")


def fetch(url, name):
    if urlparse(url).scheme != "https" or urlparse(url).hostname not in (
        "data.cms.gov",
        "download.cms.gov",
    ):
        raise ValueError("Unexpected source")
    with requests.get(url, timeout=(15, 180), stream=True) as response:
        response.raise_for_status()
        with (ROOT / name).open("wb") as file:
            for chunk in response.iter_content(1024 * 1024):
                file.write(chunk)


def prepare(existing=False):
    ROOT.mkdir(exist_ok=True)
    releases = {}
    for dataset in ["mj5m-pzi6", "xubh-q36u"]:
        if not existing:
            fetch(
                "https://data.cms.gov/provider-data/api/1/metastore/schemas/dataset/items/"
                + dataset,
                dataset + ".json",
            )
        meta = json.loads((ROOT / (dataset + ".json")).read_bytes())
        url = meta["distribution"][0]["downloadURL"]
        if not existing:
            fetch(url, dataset + ".csv")
        releases[dataset] = [meta["released"], url]
    if not existing:
        fetch("https://data.cms.gov/data.json", "catalog.json")
    data = json.loads((ROOT / "catalog.json").read_bytes())
    network = max(
        (
            r
            for d in data["dataset"]
            if d["title"].startswith(
                "Monthly Prescription Drug Plan Formulary and Pharmacy Network Information"
            )
            for r in d["distribution"]
            if r.get("downloadURL", "").endswith(".zip")
        ),
        key=lambda r: r["title"],
    )
    if not existing:
        fetch(network["downloadURL"], "network.zip")
    releases["partD"] = [network["title"], network["downloadURL"]]
    base = "https://download.cms.gov/nppes/"
    page = requests.get(base + "NPI_Files.html", timeout=45)
    page.raise_for_status()
    name = re.search(
        r"""href=['"](?:\./)?(NPPES_Data_Dissemination_[A-Za-z]+_20\d\d_V2\.zip)['"]""",
        page.text,
    )[1]
    if not existing:
        fetch(base + name, "nppes.zip")
    releases["nppes"] = name
    for kind in ["openaddresses-global", "geonames-global-postal"]:
        source = Path("../../address-sources") / kind / "source.meta.json"
        releases[kind] = hashlib.sha256(source.read_bytes()).hexdigest()
    for file in ["nppes.zip", "network.zip", "mj5m-pzi6.csv", "xubh-q36u.csv"]:
        with (ROOT / file).open("rb") as stream:
            releases[file] = hashlib.file_digest(stream, "sha256").hexdigest()
    (ROOT / "releases.json").write_text(json.dumps(releases))


if __name__ == "__main__":
    prepare("--existing" in sys.argv)

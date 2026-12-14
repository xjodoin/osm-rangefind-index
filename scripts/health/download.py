"""Download public inputs for a pinned Canadian healthcare build."""

from pathlib import Path
import sys
import re
import hashlib
from concurrent.futures import ThreadPoolExecutor
import xml.etree.ElementTree as ET
import json
import requests
import pyarrow.parquet as pq
import pyarrow.fs as fs
from registry import fetch_registries
from public_registers import trials, examiners

QC = "https://www.donneesquebec.ca/recherche/dataset/51998b55-7d4c-4381-8c20-0ac1cd9c1b87/resource/2aa06e66-c1d0-4e2f-bf3c-c2e413c3f84d/download/installationscsv.csv"
BC = "https://catalogue.data.gov.bc.ca/dataset/f5b6bfad-d06a-4952-ae47-976fb5092bcc/resource/681b4fa5-13a5-4273-a189-fc101f0f8356/download/hlbc_pharmacies.csv"
ON = "https://ws.lioservices.lrc.gov.on.ca/arcgis2/rest/services/LIO_OPEN_DATA/LIO_Open09/MapServer/26/query"
ODHF = "https://www150.statcan.gc.ca/n1/en/pub/13-26-0001/2020001/ODHF_v1.1.zip"
BUCKET = "overturemaps-us-west-2"
BASE = f"https://{BUCKET}.s3.us-west-2.amazonaws.com/"


def download(url, dest):
    with requests.get(url, stream=True, timeout=120) as res:
        res.raise_for_status()
        with dest.with_suffix(".part").open("wb") as out:
            for chunk in res.iter_content(1024 * 1024):
                out.write(chunk)
        out_path = Path(out.name)
        out_path.replace(dest)


def download_parquet(url, dest, size, etag):
    """Bound memory and pin all range reads to the listed object."""
    chunk = 32 * 1024 * 1024
    partial = dest.with_suffix(".part")
    with partial.open("wb") as stream:
        stream.truncate(size)

    def transfer(start):
        end = min(size, start + chunk) - 1
        headers = {"Range": f"bytes={start}-{end}", "If-Match": etag}
        with requests.get(url, headers=headers, stream=True, timeout=120) as response:
            response.raise_for_status()
            if response.headers.get("Content-Range") != f"bytes {start}-{end}/{size}":
                raise ValueError("Invalid Overture range")
            with partial.open("r+b") as out:
                out.seek(start)
                for data in response.iter_content(1024 * 1024):
                    out.write(data)
                if out.tell() != end + 1:
                    raise ValueError("Incomplete Overture range")

    with ThreadPoolExecutor(max_workers=8) as pool:
        list(pool.map(transfer, range(0, size, chunk)))
    pq.ParquetFile(partial)
    partial.replace(dest)


def latest_release():
    response = requests.get(
        BASE, params={"list-type": 2, "prefix": "release/", "delimiter": "/"}, timeout=60
    )
    response.raise_for_status()
    listing = ET.fromstring(response.content)
    if listing.findtext("{*}IsTruncated") != "false":
        raise ValueError("Incomplete Overture releases")
    releases = [
        e.text.split("/")[1]
        for e in listing.iterfind("{*}CommonPrefixes/{*}Prefix")
        if re.fullmatch(r"release/\d{4}-\d{2}-\d{2}\.\d+/", e.text)
    ]
    return max(releases, key=lambda value: (value[:10], int(value[11:])))


def fetch(folder, release):
    if release == "latest":
        release = latest_release()
    print("Overture", release, flush=True)
    folder.mkdir(parents=True, exist_ok=False)
    for url, name in [(QC, "qc.csv"), (BC, "bc.csv"), (ODHF, "odhf.zip")]:
        print("Downloading", name, flush=True)
        download(url, folder / name)
    rows = []
    while True:
        data = requests.get(
            ON,
            params=dict(
                where="1=1",
                outFields="*",
                outSR=4326,
                f="json",
                orderByFields="OBJECTID",
                resultOffset=len(rows),
                resultRecordCount=2000,
            ),
            timeout=90,
        ).json()
        rows.extend(data["features"])
        if not data.get("exceededTransferLimit"):
            break
        if not data["features"]:
            raise ValueError("Ontario pagination stalled")
    if len({r["attributes"]["OBJECTID"] for r in rows}) != len(rows):
        raise ValueError("Duplicate Ontario pages")
    (folder / "on.json").write_text(json.dumps(rows))
    prefix = f"release/{release}/theme=places/type=place/"
    listing = ET.fromstring(
        requests.get(BASE, params={"list-type": 2, "prefix": prefix}, timeout=60).content
    )
    if listing.findtext("{*}IsTruncated") != "false":
        raise ValueError("Incomplete Overture listing")
    s3 = fs.S3FileSystem(region="us-west-2", anonymous=True)
    for entry in listing.iterfind("{*}Contents"):
        key = entry.findtext("{*}Key")
        if not key.endswith(".parquet"):
            continue
        meta = pq.ParquetFile(f"{BUCKET}/{key}", filesystem=s3).metadata
        for i in range(meta.num_row_groups):
            group = meta.row_group(i)
            stats = {
                group.column(j).path_in_schema: group.column(j).statistics
                for j in range(group.num_columns)
            }
            if (
                stats["bbox.xmax"].max > -141.1
                and stats["bbox.xmin"].min < -52
                and stats["bbox.ymax"].max > 41
                and stats["bbox.ymin"].min < 84
            ):
                target = folder / Path(key).name
                print("Downloading", target.name, flush=True)
                download_parquet(
                    BASE + key,
                    target,
                    int(entry.findtext("{*}Size")),
                    entry.findtext("{*}ETag"),
                )
                break
    if not list(folder.glob("*.parquet")):
        raise ValueError("No Canadian Overture coverage")
    (folder / "release").write_text(release)
    fetch_registries(folder, download)
    examiners(folder)
    trials(folder)
    checksums = {}
    for path in sorted(folder.iterdir()):
        with path.open("rb") as stream:
            checksums[path.name] = hashlib.file_digest(stream, "sha256").hexdigest()
    (folder / "inputs.json").write_text(json.dumps(checksums))


if __name__ == "__main__":
    fetch(Path(sys.argv[1]), sys.argv[2])

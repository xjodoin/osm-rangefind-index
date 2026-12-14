"""Canadian practice locations in the CMS public monthly NPPES file."""

import csv
import json
import re
import zipfile
from pathlib import Path
import requests

CMS = "https://download.cms.gov/nppes/"
BC_SOURCES = json.loads(Path(__file__).with_name("bc_sources.json").read_text())


def extract(archive, target):
    with zipfile.ZipFile(archive) as z, target.open("w") as out:
        name = next(k for k in z.namelist() if re.fullmatch(r"npidata_pfile_[0-9-]+\.csv", k))
        with z.open(name) as stream:
            header = next(csv.reader([stream.readline().decode("utf-8-sig")]))
            if (
                header[33]
                != "Provider Business Practice Location Address Country Code (If outside U.S.)"
                or header[39] != "NPI Deactivation Date"
            ):
                raise ValueError("Unexpected NPPES schema")
            for raw in stream:
                if b'","CA","' not in raw:
                    continue
                r = next(csv.reader([raw.decode("utf-8", "replace")]))
                # Only active individuals with a Canadian practice. No mailing
                # address, license numbers, phone, fax, sex or other identifiers.
                if (
                    len(r) != len(header)
                    or r[1] != "1"
                    or r[33] != "CA"
                    or r[39]
                    or not r[5]
                    or not r[6]
                ):
                    continue
                out.write(
                    json.dumps([r[0], r[6], r[5], r[10], r[28], r[32], r[30], r[31]]) + "\n"
                )
    if not target.stat().st_size:
        raise ValueError("No Canadian NPPES practice records")


def fetch_registries(folder, download):
    for name, url in BC_SOURCES.items():
        download(url, folder / name)
    page = requests.get(CMS + "NPI_Files.html", timeout=45)
    page.raise_for_status()
    filename = re.search(
        r"href=['\"](?:\./)?(NPPES_Data_Dissemination_[A-Za-z]+_20\d\d_V2\.zip)['\"]", page.text
    )
    if not filename:
        raise ValueError("Cannot identify monthly NPPES archive")
    archive = folder / "cms.zip"
    download(CMS + filename[1], archive)
    extract(archive, folder / "canadian-practices.ndjson")
    archive.unlink()
    (folder / "nppes-release").write_text(filename[1])


def practices(directory, folder, norm):
    # Match a known care site on a full Canadian postal code, civic number
    # and street token. Never substitute a city or postal-area centroid.
    sites = {}
    postal = re.compile(r"\b[a-z]\d[a-z] ?\d[a-z]\d\b")

    def street(value):
        tokens = norm(value).split()
        return {
            s
            for s in tokens
            if len(s) >= 3
            and not s.isdigit()
            and s
            not in (
                "rue",
                "avenue",
                "ave",
                "street",
                "boulevard",
                "boul",
                "blvd",
                "road",
                "chemin",
                "suite",
                "unit",
                "west",
                "east",
                "north",
                "south",
            )
        }

    for site in directory.rows.values():
        address = site["details"].get("address", "")
        code = postal.search(norm(address))
        number = re.search(r"\b\d+\b", address)
        if code and number:
            sites.setdefault((code[0].replace(" ", ""), number[0]), []).append(site)
    for line in (folder / "canadian-practices.ndjson").read_text().splitlines():
        npi, first, last, cred, addr, code, city, province = json.loads(line)
        number = re.search(r"\b\d+\b", addr)
        if not number:
            continue
        matches = [
            s
            for s in sites.get((norm(code).replace(" ", ""), number[0]), [])
            if street(s["details"]["address"].split(",")[0]) & street(addr)
        ]
        if not matches:
            continue
        site = matches[0]
        if any(
            abs(s["lat"] - site["lat"]) + abs(s["lon"] - site["lon"]) > 0.002 for s in matches
        ):
            continue
        category = CREDENTIALS.get(norm(cred.replace(".", "")).split(" ")[0])
        if not category:
            continue
        ref = "nppes:" + npi
        directory.add(
            "other",
            ref,
            first.title() + " " + last.title(),
            site["lat"],
            site["lon"],
            ", ".join(x for x in (addr, city, province, code) if x),
            [category],
            professional=category,
        )
        if ref in directory.rows:
            directory.rows[ref]["details"]["listing"] = "practitioner"


# Only explicit provider-supplied credential abbreviations. No specialty
# inference from a shared building or incorporation of proprietary code sets.
CREDENTIALS = dict(
    md="physician",
    mbbs="physician",
    dds="dentist",
    dmd="dentist",
    rn="registered_nurse",
    np="nurse_practitioner",
    od="optometrist",
    pt="physiotherapist",
    dpt="physiotherapist",
    ot="occupational_therapy",
    rd="dietitian",
    msw="social_worker",
    lcsw="social_worker",
    pharmd="pharmacy",
    dc="chiropractic",
    dpm="podiatry",
    slp="speech_therapy",
)

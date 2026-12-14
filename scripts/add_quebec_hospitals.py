"""Merge public hospital sites into the Canadian place list before publication."""
import csv
import io
import json
import sys
import urllib.request
from pathlib import Path

SOURCE = "https://www.donneesquebec.ca/recherche/dataset/51998b55-7d4c-4381-8c20-0ac1cd9c1b87/resource/2aa06e66-c1d0-4e2f-bf3c-c2e413c3f84d/download/installationscsv.csv"
with urllib.request.urlopen(SOURCE, timeout=60) as response:
    sites = list(csv.DictReader(io.TextIOWrapper(response, encoding="utf-8-sig")))
index = json.loads(Path(sys.argv[1]).read_text())
rows = []
for site in sites:
    if "Oui" not in (site["CHSGS"], site["CHPSY"]):
        continue
    if not site["LATITUDE"] or not site["LONGITUDE"]:
        continue
    lat, lon = float(site["LATITUDE"]), float(site["LONGITUDE"])
    if not (44 < lat < 63 and -80 < lon < -57):
        continue
    rows.append(["qc/" + site["INSTAL_COD"], site["INSTAL_NOM"], "quebec",
                 lat, lon, "hospital", 0, site["MUN_NOM"]])
if not rows:
    raise ValueError("Hospital data unavailable")
index["rows"].extend(rows)
index["hospitals"] = {
    "source": SOURCE, "date": max(site["DATE_MAJ"] for site in sites),
    "attribution": "Ministère de la Santé, de la Prévention et des Aînés, Québec, CC BY 4.0",
    "license": "https://creativecommons.org/licenses/by/4.0/",
    "changes": "Selected hospital sites and normalized the fields."
}
Path(sys.argv[2]).write_text(json.dumps(index, ensure_ascii=False, separators=(",", ":")))

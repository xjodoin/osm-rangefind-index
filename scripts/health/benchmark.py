"""Measure coverage against five frozen samples from the OSM search API."""

import sys
import json
import gzip
from pathlib import Path

from django.conf import settings

settings.configure(RANGEFIND_HEALTH_DIR=sys.argv[1])
from account.services.rangefind import search

with gzip.open(Path(sys.argv[1]) / "pharmacy.json.gz") as stream:
    entries = json.load(stream)["rows"]
lookup = {key: row for row in entries for key in row["details"]["sources"]}
original, matched, fresh = [], [], []
hits = 0
centres = {
    45.5017: -73.5673,
    45.5571: -73.7212,
    46.8137: -71.2084,
    43.6535: -79.3839,
    49.26: -123.114,
}
for line in Path(sys.argv[2]).read_text().splitlines():
    city = json.loads(line)
    lat = city["lat"]
    fresh.extend(search("pharmacy", "pharmacy", (lat, centres.pop(lat)), 20))
    for key, name, address, detail, _ in city["rows"]:
        original.append(dict(detail or {}, address=address))
        ref = "osm:" + key
        row = lookup.get(ref)
        if row:
            matched.append(row["details"])
            hits += any(
                ref in result["details"]["sources"]
                for result in search("pharmacy", name, (row["lat"], row["lon"]))
            )
if centres or len(original) != 100 or len({r["id"] for r in fresh}) != 100:
    raise ValueError("Expected 20 results in each of five distinct areas")
print("Top 10 by original name at the matched site coordinates", hits)
fields = ["address", "phone", "website", "opening_hours", "email", "fax"]
print("sample count", *fields)
for label, group in [
    ("original", original),
    ("matched", matched),
    ("fresh", [r["details"] for r in fresh]),
]:
    print(label, len(group), *(sum(bool(x.get(k)) for x in group) for k in fields))

"""Check a frozen Canadian release with the TakeCare ranking implementation."""

import gzip
import hashlib
import json
from pathlib import Path
import sys
from django.conf import settings

settings.configure()
from account.services import rangefind as rf

CASES = [
    ("cardiologist", "cardiologue", "Cardiology"),
    ("endocrinologist", "endocrinologue", "Endocrinology and metabolism"),
    ("dietitian", "diététiste", "Dietitian"),
    ("psychologist", "psychologue", "Psychology"),
    ("social worker", "travailleur social", "Social worker"),
    ("registered nurse", "infirmière autorisée", "Registered nurse"),
    ("nurse practitioner", "infirmière praticienne", "Nurse practitioner"),
    ("occupational therapist", "ergothérapeute", "Occupational therapy"),
    ("physiotherapist", "physiothérapeute", "Physiotherapy"),
    ("dentist", "dentiste", "Dentistry"),
    ("pharmacist", "pharmacien", "Pharmacy"),
    ("audiologist", "audiologiste", "Audiology"),
    ("midwife", "sage femme", "Midwifery"),
    ("speech therapist", "orthophoniste", "Speech-language pathology"),
    ("pediatrician", "pédiatre", "Pediatrics"),
    ("psychiatrist", "psychiatre", "Psychiatry"),
    ("dermatologist", "dermatologue", "Dermatology"),
    ("podiatrist", "podiatre", "Podiatry"),
    ("optometrist", "optométriste", "Optometry"),
    ("chiropractor", "chiropraticien", "Chiropractic"),
]
root = Path(sys.argv[1])
manifest = json.loads((root / "manifest.json").read_bytes())
indexes = {}
for kind, metadata in manifest["partitions"].items():
    data = (root / (kind + ".json.gz")).read_bytes()
    if hashlib.sha256(data).hexdigest() != metadata["sha256"]:
        raise ValueError("Digest mismatch for " + kind)
    indexes[kind] = json.loads(gzip.decompress(data))

# Exercise the same warm path as a worker with all seven validated partitions.
rf._partitions.update({k: (float("inf"), None, v) for k, v in indexes.items()})
location = (45.5017, -73.5673)
shared = hits = total = relevant = 0
for en, fr, label in CASES:
    matches = []
    for query in (en, fr):
        results = rf.search_professionals(query, location)
        ids = {row["id"] for row in results if row["details"]["discipline"]["en"] == label}
        hits += bool(ids)
        total += len(results)
        relevant += len(ids)
        matches.append(ids)
    shared += bool(matches[0] & matches[1])
    print(en, fr, len(matches[0]), len(matches[1]), len(matches[0] & matches[1]))

rows = [row for index in indexes.values() for row in index["rows"]]
named = [row for row in rows if row["details"].get("listing") == "practitioner"]
found = sum(
    any(
        x["id"] == row["id"]
        for x in rf.search_professionals(row["name"], (row["lat"], row["lon"]))
    )
    for row in named
)
print("Listings", len(rows), "with labels", sum("discipline" in row["details"] for row in rows))
print(
    "Top ten exact discipline hits",
    hits,
    "of",
    2 * len(CASES),
    "matching rows",
    relevant,
    "of",
    total,
)
print("Pairs sharing a matching listing", shared, "of", len(CASES))
print("Named listings in top ten at own site", found, "of", len(named))
without_location = sum(
    any(x["id"] == row["id"] for x in rf.search_professionals(row["name"])) for row in named
)
print("Named listings in top ten without coordinates", without_location, "of", len(named))
print("Distinct normalized names", len({row["key"] for row in named}))

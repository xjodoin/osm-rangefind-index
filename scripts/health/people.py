"""Join public professional roles to Canadian site records without inferring practice details."""

from datetime import datetime, timezone
import gzip
import hashlib
import json
import re
import sys
from collections import defaultdict, Counter
from pathlib import Path
from professions import folded

POSTAL = re.compile(r"\b[abceghj-nprstvxy]\d[a-z] ?\d[a-z]\d\b")
ALIAS = {
    "iucpq": "institut universitaire de cardiologie et de pneumologie de quebec",
    "jewish general hospital": "general juif",
    "montreal heart institute": "institut de cardiologie de montreal",
    "montreal children s hospital": "hopital de montreal pour enfants",
    "mcgill university health centre": "centre universitaire de sante mcgill",
    "muhc": "centre universitaire de sante mcgill",
    "chum": "centre hospitalier de l universite de montreal",
    "chu sainte justine": "sainte justine",
    "hospital for sick children": "sick children",
    "sickkids": "sick children",
    "uhn": "university health network",
}


def code(text):
    m = POSTAL.search(folded(text))
    return m[0].replace(" ", "") if m else ""


def clean(value):
    s = folded(value).replace("center", "centre")
    for a, b in ALIAS.items():
        s = re.sub(r"\b" + a + r"\b", b, s)
    return s


def tokens(value):
    return set(clean(value).split()) - set(
        "of the hospital hopital a de du la le et les des l university universite universitaire general s centre health sciences research recherche clinique clinic medical sante campus site institut institute for and".split()
    )


def investigator(value):
    # Accept explicit clinical credentials only. Do not infer physician status from Dr or PhD.
    v = value.replace(".", "")
    match = re.search(r"\b(MD|MBBS|MDCM|DDS|DMD|RN|PharmD|BDS|DPT)\b", v, re.I)
    if not match:
        return
    name = re.sub(
        r"^(dr|dre|prof|professor) +", "", v[: match.start()].split(",")[0].strip(), flags=re.I
    ).strip()
    name = re.sub(r"\b(?:dr|dre) +", "", name, flags=re.I).strip()
    if not 2 <= len(name.split()) <= 6 or not all(c.isalpha() or c in " -'’" for c in name):
        return
    if set(folded(name).split()) & set(
        "contact investigator site director hospital clinic information study research unknown phd msc principal see".split()
    ):
        return
    return name, match[1].lower()


def same_place(rows):
    if not rows:
        return
    first = rows[0]
    if all(abs(r["lat"] - first["lat"]) + abs(r["lon"] - first["lon"]) < 0.004 for r in rows):
        return first


def records(indexes, folder):
    places = defaultdict(list)
    hospitals = set()
    for kind, idx in indexes.items():
        for row in idx["rows"]:
            address = row["details"].get("address", "")
            pc = code(address)
            if pc and row["details"].get("listing") != "practitioner":
                places[pc].append(row)
                if kind == "hospital":
                    hospitals.add(row["id"])

    for line in (folder / "examiners.ndjson").read_text().splitlines():
        key, name, address, city, province, pc = json.loads(line)
        parts = re.sub(r"\([^)]*\)|\*", "", name).strip().split(",")
        if not address or len(parts) != 2 or not all(p.strip() for p in parts):
            continue
        street = re.sub(r"^\s*\d+\s*-\s*(?=\d)", "", address)
        nums = re.findall(r"\b\d+\b", street)
        if not nums:
            continue
        words = tokens(street) - set(
            "road street rue blvd boulevard ave avenue rd st unit suite west east sud nord chemin drive dr".split()
        )
        words = {w for w in words if len(w) > 2 and not w.isdigit()}
        matches = []
        for r in places[code(pc)]:
            a = r["details"]["address"]
            if nums[0] in re.findall(r"\b\d+\b", a)[:2] and words.intersection(tokens(a)):
                matches.append(r)
        site = same_place(matches)
        if site:
            yield "tc:" + key, " ".join(
                x.strip().title() for x in reversed(parts)
            ), site, "Marine medical examiner", "Médecin examinateur maritime", "physician médecin doctor docteur marine maritime", [
                "tc:" + key
            ]

    groups = {}
    for line in (folder / "trials.ndjson").read_text().splitlines():
        nct, date, raw, facility, city, state, pc = json.loads(line)
        person = investigator(raw)
        if not person or not code(pc) or not folded(city):
            continue
        name, credential = person
        distinct = tokens(facility)
        if not distinct:
            continue
        # Bilingual campus names with a shared street address. Keep the
        # postal and city checks even for these known hospital aliases.
        if code(pc) == "h4a3j1" and (
            "centre universitaire de sante mcgill" in clean(facility)
            or "cusm" in clean(facility)
        ):
            distinct = {"glen"}
        matches = []
        for r in places[code(pc)]:
            if folded(city) not in [folded(x) for x in r["details"]["address"].split(",")]:
                continue
            if r["id"] not in hospitals and clean(facility) != clean(r["name"]):
                continue
            if re.search(
                r"\b(emergency|urgence|parking|fondation|foundation|pharmacy|pharmacie|drugstore)\b",
                r["key"],
            ):
                continue
            common = tokens(r["name"]) & distinct
            if not common:
                continue
            if common == {folded(city)} and len(distinct) > 1:
                continue
            if (
                len(common) >= 2
                or (
                    common == distinct
                    and any(len(x) >= 5 or x in {"glen", "juif"} for x in common)
                )
                or clean(facility) == clean(r["name"])
            ):
                matches.append(r)
        official = [r for r in matches if r["id"].startswith(("on:", "qc:", "bc-hospital:"))]
        exact = [r for r in (official or matches) if clean(r["name"]) == clean(facility)]
        site = same_place(exact or official or matches)
        if not site:
            continue
        role = {
            "dds": "dentist",
            "dmd": "dentist",
            "bds": "dentist",
            "rn": "nurse",
            "pharmd": "pharmacist",
            "dpt": "physiotherapist",
        }.get(credential, "physician")
        fr = {
            "dentist": "dentiste",
            "nurse": "personnel infirmier",
            "pharmacist": "pharmacien",
            "physiotherapist": "physiothérapeute",
            "physician": "médecin",
        }[role]
        key = folded(name) + "|" + role + "|" + code(pc)
        if key not in groups:
            groups[key] = (
                "ct:" + hashlib.sha256(key.encode()).hexdigest()[:24],
                name,
                site,
                "Clinical investigator (" + role + ")",
                "Recherche clinique (" + fr + ")",
                credential + " " + ("doctor docteur" if role == "physician" else ""),
                [],
            )
        groups[key][-1].append("ct:" + nct)
    yield from groups.values()


def extend(folder, output):
    manifest = json.loads((output / "manifest.json").read_bytes())
    indexes = {
        k: json.loads(gzip.decompress((output / (k + ".json.gz")).read_bytes()))
        for k in manifest["partitions"]
    }
    dest = indexes["other"]
    if any(r["id"].startswith(("tc:", "ct:")) for r in dest["rows"]):
        raise ValueError("Expected a fresh base build")
    counts = Counter()
    for key, name, site, en, fr, aliases, sources in records(indexes, folder):
        details = {
            "listing": "practitioner",
            "discipline": {"en": en, "fr": fr},
            "address": site["details"]["address"],
            "sources": sorted(set(sources)) + [site["id"]],
            "facility": site["name"],
        }
        if key.startswith("ct:"):
            details["study_site_only"] = True
            details["address"] = "Study site / Site d’étude — " + details["address"]
        words = " " + folded(
            " ".join([name, en, fr, aliases, site["name"], details["address"]])
        )
        row = dict(
            id=key,
            name=name,
            lat=site["lat"],
            lon=site["lon"],
            details=details,
            key=folded(name),
            words=words,
        )
        i = len(dest["rows"])
        dest["rows"].append(row)
        for prefix in sorted({w[:3] for w in words.split() if len(w) >= 3}):
            dest["postings"].setdefault(prefix, []).append(i)
        counts[key.split(":")[0]] += 1
    print(counts, flush=True)
    if counts["tc"] < 70 or counts["ct"] < 850:
        raise ValueError("Insufficient professional registry coverage")
    data = json.dumps(dest, separators=(",", ":"), ensure_ascii=False).encode()
    zipped = gzip.compress(data, compresslevel=6, mtime=0)
    if len(data) > 64 * 1024**2 or len(zipped) > 16 * 1024**2:
        raise ValueError("Partition exceeds client bounds")
    (output / "other.json.gz").write_bytes(zipped)
    manifest["partitions"]["other"].update(
        count=len(dest["rows"]), sha256=hashlib.sha256(zipped).hexdigest()
    )
    manifest["clinicaltrials_processed"] = (folder / "trial-version").read_text().strip()
    manifest["attribution"] = (
        Path(__file__).with_name("NOTICE.md").read_text()
        + "\nClinicalTrials.gov processing timestamp: "
        + manifest["clinicaltrials_processed"]
        + "\n"
    )
    for filename in ("examiners.ndjson", "trials.ndjson", "trial-version"):
        manifest["inputs"][filename] = hashlib.sha256(
            (folder / filename).read_bytes()
        ).hexdigest()
    manifest["built"] = (
        datetime.now(timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")
    )
    (output / "manifest.json").write_text(json.dumps(manifest, ensure_ascii=False))


if __name__ == "__main__":
    extend(Path(sys.argv[1]), Path(sys.argv[2]))

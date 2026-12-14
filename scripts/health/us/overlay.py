"""Enrich only previously unmapped listings, preserving IDs and route membership."""

import csv, json, sqlite3
from pathlib import Path
from collections import Counter
from datetime import datetime, timezone
from build import OUT, put, packed
from geo import key, canon, read
from points import postcode_index, distance


def estimate(site, result, places):
    if len(result) != 4 or result[0] != "Match" or result[1] not in ("Exact", "Non_Exact"):
        return
    street, city, state, z = site
    parts = result[2].upper().rsplit(", ", 3)
    if len(parts) != 4:
        return
    road, town, st, zip5 = parts
    if st != state or road.split(" ", 1)[0] != street.split(" ", 1)[0]:
        return
    x, y = map(float, result[3].split(","))
    if not (17 <= y <= 73 and (-180 <= x <= -64 or 170 <= x <= 180)):
        return
    ref = places.get(z)
    if ref and (ref[0] != st or distance(y, x, *ref[1:]) > 80000):
        return
    if result[1] != "Exact" and canon(road).replace(" ", "") != street.replace(" ", ""):
        return
    if zip5 != z and (city != town or not ref or distance(y, x, *ref[1:]) > 25000):
        return
    return (round(y, 6), round(x, 6), 7)


def resolve():
    places = postcode_index()
    locations = {}
    conflicts = set()
    for name in ("shared", "points-5", "points-4", "points-6", "points-0"):
        with open(name + ".csv") as f:
            for *site, y, x, q in csv.reader(f):
                site = tuple(site)
                p = (float(y), float(x), int(q))
                old = locations.setdefault(site, p)
                if distance(*old[:2], *p[:2]) > 150:
                    conflicts.add(site)
    for site in conflicts:
        del locations[site]
    for name in ("locality.csv", "campus.csv"):
        with open(name) as f:
            for *site, y, x, q in csv.reader(f):
                site = tuple(site)
                if site in conflicts:
                    continue
                p = (float(y), float(x), int(q))
                old = locations.setdefault(site, p)
                if old[2] in (8, 9) and distance(*old[:2], *p[:2]) > 150:
                    del locations[site]
                    conflicts.add(site)
    errors = []
    with sqlite3.connect("../census.sqlite") as db:
        for a, b in db.execute("select site,result from matches where ts>unixepoch()-90*86400"):
            site = tuple(json.loads(a))
            if site in conflicts:
                continue
            p = estimate(site, json.loads(b), places)
            if p:
                if site in locations:
                    gap = distance(*p[:2], *locations[site][:2])
                    if locations[site][2] in (8, 9):
                        if gap > 500:
                            del locations[site]
                            conflicts.add(site)
                    else:
                        errors.append(gap)
                else:
                    locations[site] = p
    errors.sort()
    print(
        "Cross-check",
        len(errors),
        [round(errors[int(len(errors) * f)]) for f in (0.5, 0.95, 0.99)] if errors else [],
        "conflicts",
        len(conflicts),
        flush=True,
    )
    return locations


def apply():
    locations = resolve()
    m = json.loads((OUT / "manifest.json").read_bytes())
    index = read(m["routing"])
    changes = {}
    quality = Counter()
    extra = 0
    for k in sorted(index["areas"]):
        rows = read(k)
        for row in rows:
            if row[7] is None:
                p = locations.get(key(row[5]))
                if p:
                    row[7], row[8], row[10] = round(p[0], 6), round(p[1], 6), p[2]
                    extra += 1
            quality[str(row[10]) if row[7] is not None else "missing"] += 1
        changes[k] = put(rows)
    for route in index["routes"]:
        route[5] = [changes[k] for k in route[5]]
    index["areas"] = {changes[k]: v for k, v in index["areas"].items()}
    m["routing"] = put(index)
    m["counts"]["mapped"] += extra
    m["counts"]["address_only"] -= extra
    m["quality"] = quality
    m["address_sources"] = dict(
        nad=Path("nad-release").read_text(),
        overture=Path("overture-release").read_text(),
        census="Public_AR_Current",
    )
    m["attribution"] = Path(__file__).with_name("NOTICE.md").read_text()
    m["built"] = datetime.now(timezone.utc).isoformat()
    print(m["counts"], quality, flush=True)
    (OUT / "manifest.json").write_bytes(packed(m))


if __name__ == "__main__":
    apply()

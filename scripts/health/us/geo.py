"""Deduplicate public practice addresses and reuse unambiguous site points."""

import re, json, gzip, hashlib, collections, csv
from pathlib import Path

abbr = dict(
    zip(
        "NORTH SOUTH EAST WEST NORTHEAST NORTHWEST SOUTHEAST SOUTHWEST STREET ROAD AVENUE DRIVE BOULEVARD LANE CIRCLE PLACE COURT PARKWAY HIGHWAY TERRACE TURNPIKE CENTER SQUARE PLAZA TRAIL EXPRESSWAY ROUTE MOUNT SAINT".split(),
        "N S E W NE NW SE SW ST RD AVE DR BLVD LN CIR PL CT PKWY HWY TER TPKE CTR SQ PLZ TRL EXPY RTE MT ST".split(),
    )
)
unit = re.compile(
    r"\s+(?:SUITE|STE|UNIT|APT|BLDG|BUILDING|FLOOR|FL|ROOM|RM|DEPT|OFFICE|#)(?:\b|(?=\d))|\s+\d+(?:ST|ND|RD|TH)\s+(?:FLOOR|FL)\b"
)


def canon(street):
    s = unit.split(street.replace(".", "").upper())[0].strip()
    if not re.match(r"^\d+[A-Z]?(?:-\d+)?\s+", s):
        return ""
    return " ".join(abbr.get(t, t) for t in s.split())


def ok(a):
    return (a[1] - a[0]) < 0.0002 and (a[3] - a[2]) < 0.0002


def add(tab, key, y, x):
    if key in tab:
        a = tab[key]
        a[0] = min(y, a[0])
        a[1] = max(y, a[1])
        a[2] = min(x, a[2])
        a[3] = max(x, a[3])
    else:
        tab[key] = [y, y, x, x]


def key(addr):
    a = addr.upper().rsplit(", ", 2)
    if len(a) != 3 or not re.fullmatch("[A-Z]{2} [0-9]{5}", a[2]):
        return
    street = canon(a[0].split(",")[0])
    if street and len(street.split()) >= 2:
        return (street, a[1], *a[2].split())


def read(k):
    data = Path("output", k + ".json.gz").read_bytes()
    if hashlib.sha256(data).hexdigest() != k:
        raise ValueError(k)
    return json.loads(gzip.decompress(data))


def prepare():
    m = json.loads(Path("output/manifest.json").read_bytes())
    index = read(m["routing"])
    states = collections.defaultdict(set)
    for z, city, state, y, x, keys in index["routes"]:
        states[state].update(keys)

    with open("targets.csv", "w") as out, open("shared.csv", "w") as matched:
        for st in sorted(states):
            exact = {}
            miss = collections.Counter()
            for k in sorted(states[st]):
                for r in read(k):
                    if r[0] == "osm":
                        continue
                    site = key(r[5])
                    if not site or site[2] != st:
                        continue
                    if r[7] is None:
                        miss[site] += 1
                    elif r[10] == 1:
                        add(exact, site, r[7], r[8])
            for site, n in sorted(miss.items()):
                a = exact.get(site)
                if a and ok(a):
                    csv.writer(matched).writerow(
                        (*site, (a[0] + a[1]) / 2, (a[2] + a[3]) / 2, 3)
                    )
                else:
                    csv.writer(out).writerow((*site, n))
            out.flush()


if __name__ == "__main__":
    prepare()

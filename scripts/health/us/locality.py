"""Cross-check institutional ZIP aliases against unique same-city street points."""

import csv, json, collections
from pathlib import Path
from geo import read, key, add
from campus import base
from points import postcode_index, distance


def main():
    m = json.loads(Path("output/manifest.json").read_bytes())
    index = read(m["routing"])
    places = postcode_index()
    addresses = collections.defaultdict(list)
    with open("targets.csv") as f:
        for street, city, state, z, n in csv.reader(f):
            addresses[base(street), city, state].append((street, city, state, z))
    anchors = {}
    for k in sorted(index["areas"]):
        for r in read(k):
            if r[10] != 1:
                continue
            site = key(r[5])
            if site and site[:3] in addresses:
                add(anchors, site[:3], r[7], r[8])
    for path in sorted(Path(".").glob("points-*.csv")):
        with path.open() as f:
            for street, city, state, z, y, x, q in csv.reader(f):
                add(anchors, (street, city, state), float(y), float(x))
    with open("locality.csv", "w") as out:
        w = csv.writer(out)
        for k, (a, b, c, d) in sorted(anchors.items()):
            if distance(a, c, b, d) > 60:
                continue
            for site in addresses.get(k, ()):
                ref = places.get(site[3])
                if ref and ref[0] == site[2] and distance(a, c, *ref[1:]) < 25000:
                    w.writerow((*site, (a + b) / 2, (c + d) / 2, 9))


if __name__ == "__main__":
    main()

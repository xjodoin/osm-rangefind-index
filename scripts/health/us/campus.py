"""Recover campus addresses and secondary unit variants as approximate locations."""

import csv, re
from collections import defaultdict

from points import distance, postcode_index, norm
from sources import connect


def base(road):
    return re.split(r"\s+(?:#|PMB\b|SUITE\d|STE\d|[A-Z]\d+-\d+\b|[A-Z]-\d+\b)", road)[0]


def variants(road):
    yield road
    parts = road.split()
    if len(parts) > 2 and parts[0] in {"N", "E", "W", "S", "NW", "SW", "NE", "SE"}:
        yield " ".join(parts[1:])


def main():
    places = postcode_index()
    db = connect()
    db.execute(
        "create table wanted as select distinct split_part(column0,' ',1) as num,column2 st from read_csv('targets.csv',header=false,all_varchar=true)"
    )
    states = defaultdict(lambda: defaultdict(list))
    with open("targets.csv") as f:
        for *site, n in csv.reader(f):
            street, city, state, z = site
            states[state][base(street)].append(tuple(site))
    with open("campus.csv", "w") as out:
        for st, targets in sorted(states.items()):
            hits = defaultdict(set)
            cursor = db.execute(f"""select distinct num,road,zip,lat,lon from
                (select split_part(street,' ',1) num,substr(street,strpos(street,' ')+1) road,zip,lat,lon from 'stage/{st}.parquet') p
                semi join wanted w on p.num=w.num and w.st='{st}'""")
            while rows := cursor.fetchmany(40000):
                for num, road, z, y, x in rows:
                    full = norm(road)
                    for variant in variants(full):
                        for site in targets.get(num + " " + variant, ()):
                            ref = places.get(site[3])
                            if not ref or ref[0] != st:
                                continue
                            limit = 15000 if site[3] == z else 2500
                            if site[3] != z and variant != full:
                                continue
                            if distance(y, x, *ref[1:]) < limit:
                                hits[site].add((y, x))
            for site, coords in sorted(hits.items()):
                ys, xs = zip(*coords)
                if distance(min(ys), min(xs), max(ys), max(xs)) > 300:
                    continue
                mid = (sum(ys) / len(ys), sum(xs) / len(xs))
                y, x = min(sorted(coords), key=lambda p: distance(*p, *mid))
                csv.writer(out).writerow((*site, y, x, 8))
            print(st, len(hits), flush=True)


if __name__ == "__main__":
    main()

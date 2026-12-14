"""Join authoritative address points using number, street and locality."""

import csv, math, struct, sys, json
from collections import defaultdict
from pathlib import Path
from sources import connect, STATES
from geo import canon, add, read
from functools import lru_cache


def distance(y, x, a, b):
    return 111000 * math.hypot(y - a, (x - b) * math.cos(math.radians(y)))


@lru_cache(200000)
def norm(s):
    return canon("1 " + s)[2:]


def postcode_index():
    m = json.loads(Path("output/manifest.json").read_bytes())
    return {z: (st, y, x) for z, c, st, y, x, _ in read(m["routing"])["routes"]}


def scan(source):
    db = connect()
    places = postcode_index()
    targets = defaultdict(list)
    with open("targets.csv") as f:
        for *site, n in csv.reader(f):
            targets[site[0]].append(tuple(site))
    db.execute(
        "create table wanted as select distinct split_part(column0,' ',1) as num, left(split_part(column0,' ',2),1) initial from read_csv('targets.csv',header=false,all_varchar=true)"
    )
    result = {}

    def process(sql):
        cursor = db.execute(
            f"""select p.* from ({sql}) p semi join wanted w on w.num=p.num and left(p.road,1)=w.initial"""
        )
        while rows := cursor.fetchmany(30000):
            for num, road, city, state, z, y, x in rows:
                candidates = targets.get(num + " " + norm(road))
                if not candidates:
                    continue
                if source == 6:
                    if len(y) != 21 or y[:5] != b"\x01\x01\0\0\0":
                        continue
                    x, y = struct.unpack("<dd", y[5:])
                if (
                    not y
                    or not x
                    or not (17 <= y <= 73 and (-180 <= x <= -64 or 170 <= x <= 180))
                ):
                    continue
                for site in candidates:
                    street, municipality, st, zipcode = site
                    if state and state != st:
                        continue
                    ref = places.get(zipcode)
                    if z == zipcode:
                        if ref and (ref[0] != st or distance(y, x, *ref[1:]) > 80000):
                            continue
                        rank = 0
                    elif (
                        state == st
                        and city == municipality
                        and ref
                        and distance(y, x, *ref[1:]) < 8000
                    ):
                        rank = 1
                    else:
                        continue
                    add(result, (site, rank), y, x)

    if source == 0:
        for st, region in STATES.items():
            src = Path("../../regions") / region / "data/osm-enriched-places.jsonl.gz"
            if not src.exists():
                continue
            before = src.stat()
            process(
                f"""select upper(trim(house_number)) num,upper(trim(street)) road,upper(trim(city)),'{st}',left(postcode,5),lat,lon from read_json('{src}',format='newline_delimited',columns={{house_number:'varchar',street:'varchar',city:'varchar',postcode:'varchar',lat:'double',lon:'double'}}) where house_number!='' and street!='' and postcode!=''"""
            )
            if (src.stat().st_ino, src.stat().st_mtime_ns) != (
                before.st_ino,
                before.st_mtime_ns,
            ):
                raise ValueError("OSM snapshot changed")
            print(st, len(result), flush=True)
    if source == 4:
        for state in STATES:
            process(
                f"""select split_part(street,' ',1) num,substr(street,strpos(street,' ')+1) road,city,'{state}',zip,lat,lon from 'stage/{state}.parquet'"""
            )
            print(state, len(result), flush=True)
    if source == 5:
        process(
            """select upper(trim(AddNo_Full)) num,upper(trim(StNam_Full)) road, upper(coalesce(nullif(Post_City,'Not stated'),Inc_Muni)),State,left(Zip_Code,5),try_cast(Latitude as double),try_cast(Longitude as double) from read_csv('/dev/stdin',header=true,all_varchar=true,delim=',',quote='"',escape='"',strict_mode=false,ignore_errors=true) where coalesce(upper(Lifecycle),'') not in ('RETIRED','PROPOSED','DEMOLISHED')"""
        )
    if source == 6:
        process(
            """select upper(trim(number)) num,upper(trim(street)) road,upper(postal_city),NULL,left(postcode,5),geometry,NULL from read_parquet('overture/*.parquet') where starts_with(sources[1].license,'LicenseRef-Public-Domain-US')"""
        )
    with open(f"points-{source}.csv", "w") as out:
        for (site, rank), (a, b, c, d) in sorted(result.items()):
            if rank and (site, 0) in result:
                continue
            if distance(a, c, b, d) < 60:
                csv.writer(out).writerow((*site, (a + b) / 2, (c + d) / 2, source))


if __name__ == "__main__":
    scan(int(sys.argv[1]))

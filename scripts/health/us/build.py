"""US healthcare directory v1. Partition on geography, never on a patient's query."""

import gzip, hashlib, json, re, sys, zipfile
from collections import Counter, defaultdict
from datetime import datetime, timezone
from functools import lru_cache
from sources import STATES, connect, Path
from vocabulary import VOCAB, discipline, kind

OUT = Path("output")


def packed(value):
    return json.dumps(
        value, ensure_ascii=False, separators=(",", ":"), allow_nan=False
    ).encode()


def put(value):
    raw = packed(value)
    data = gzip.compress(raw, compresslevel=2, mtime=0)
    if len(raw) > 24000000 or len(data) > 10000000:
        raise ValueError("Oversized US partition")
    digest = hashlib.sha256(data).hexdigest()
    (OUT / (digest + ".json.gz")).write_bytes(data)
    return digest


def postal():
    lookup = {}
    with zipfile.ZipFile(
        "../../address-sources/geonames-global-postal/source.zip"
    ) as z, z.open("allCountries.txt") as raw:
        for b in raw:
            if not b.startswith((b"US\t", b"PR\t")):
                continue
            r = b.decode().split("\t")
            state = "PR" if r[0] == "PR" else r[4]
            if state in STATES and re.fullmatch("[0-9]{5}", r[1]) and r[9] and r[10]:
                lookup[state, r[1]] = [r[2], round(float(r[9]), 5), round(float(r[10]), 5)]
    if len(lookup) < 35000:
        raise ValueError("Missing US postal coverage")
    return lookup


def orgcode(name):
    s = name.lower()
    for pattern, code in ORGS:
        if pattern.search(s):
            return code


ORGS = [
    (re.compile(r"\b(?:" + p + r")\b"), c)
    for p, c in [
        ("pharmacy|pharmacies|drug store", "pharmacy"),
        ("laboratory|laboratories|diagnostic lab|medical lab", "laboratory"),
        ("urgent care|walk.in clinic", "walk_in_clinic"),
        ("family practice|family medicine", "family_practice"),
        ("dental|dentistry|dentist", "dentist"),
        ("physical therapy|physiotherapy", "physical_therapy"),
        ("occupational therapy", "occupational_therapy"),
        ("optometry|optometric", "optometry"),
        ("chiropractic", "chiropractic"),
        ("clinic|medical center|health center", "clinic"),
    ]
]


def typename(code):
    return {
        "walk_in_clinic": "clinic",
        "doctors": "clinic",
        "doctor": "clinic",
        "doctors_office": "clinic",
        "drugstore": "pharmacy",
    }.get(code, kind(code))


def phone(number):
    digits = re.sub(r"\D", "", number or "")
    if len(digits) == 11 and digits[0] == "1":
        digits = digits[1:]
    return digits if len(digits) == 10 and len(set(digits)) > 1 else None


@lru_cache(None)
def cmscode(label):
    code = discipline(label)
    if code not in VOCAB:
        raise ValueError(label)
    return code


def sites(db, st):
    for category, query in [
        (
            "cms",
            """select c.npi,c.given||' '||c.surname,c.specialty,street,c.suite,city,zip,c.phone,c.facility,lat,lon,quality from 'stage/active.parquet' c left join loc using(city,street,zip) where c.state=?""",
        ),
        (
            "npi",
            """select c.npi,c.given||' '||c.surname,c.code,street,c.suite,city,zip,c.phone,NULL,lat,lon,quality from 'stage/additional.parquet' c left join loc using(city,street,zip) where c.state=?""",
        ),
        (
            "org",
            """select a.npi,coalesce(a.alias,a.org),case when b.npi is not null then 'retail' end,street,a.suite,city,zip,a.phone,a.org,lat,lon,quality from 'stage/npi.parquet' a left join retail b using(npi,zip) left join loc using(city,street,zip) where a.state=? and entity='2'""",
        ),
        (
            "hospital",
            """select id,name,'hospital',street,NULL,city,zip,phone,NULL,lat,lon,quality from hospitals left join loc using(city,street,zip) where state=?""",
        ),
    ]:
        db.execute(query, [st])
        while batch := db.fetchmany(5000):
            for (
                uid,
                name,
                spec,
                street,
                suite,
                city,
                z,
                tel,
                facility,
                lat,
                lon,
                quality,
            ) in batch:
                if (
                    not name
                    or not city
                    or not z
                    or not street
                    or len(name) > 255
                    or re.match(r"^P[. ]*O[. ]*BOX\b", street, re.I)
                ):
                    continue
                if category == "org":
                    code = "pharmacy" if spec else orgcode(name)
                    if not code or re.search(
                        r"\b(veterinary|animal|veterinarian|wholesale)\b", name, re.I
                    ):
                        continue
                else:
                    code = cmscode(spec) if category == "cms" else spec
                source = "retail" if spec == "retail" else category
                address = ", ".join(x for x in (street, suite, city, st + " " + z) if x)
                key = uid
                if category == "cms":
                    key += "-" + hashlib.sha256(address.encode()).hexdigest()[:16]
                yield z, city, [
                    source,
                    key,
                    typename(code),
                    code,
                    name,
                    address,
                    phone(tel),
                    lat,
                    lon,
                    facility if facility != name else None,
                    quality,
                ]


def osm(st):
    with open("stage/" + st + ".osm") as file:
        for line in file:
            r = json.loads(line)
            if r.get("category") not in ("healthcare", "amenity", "shop") or r.get(
                "country", "US"
            ) not in ("US", "USA", "United States", "PR"):
                continue
            if len(r.get("state") or "") == 2 and r["state"].upper() != st:
                continue
            name = r.get("name")
            code = r.get("type")
            if (
                not name
                or code not in VOCAB
                or re.search(r"\b(animal|veterinary|parking|veterinarian)\b", name, re.I)
            ):
                continue
            detail = r.get("details") or {}
            if not r.get("lat") or not r.get("lon"):
                continue
            yield str(r.get("postcode") or "")[:5], r.get("city") or "", [
                "osm",
                r["id"],
                typename(code),
                code,
                name,
                r.get("address") or r.get("city") or "",
                phone(detail.get("phone")),
                r["lat"],
                r["lon"],
                None,
                0,
            ]


def partition(rows, areas):
    if len(rows) > 24000:
        mid = len(rows) // 2
        return partition(rows[:mid], areas) + partition(rows[mid:], areas)
    digest = put(rows)
    areas[digest] = len(rows)
    return [digest]


def build_state(st, post, db):
    db.execute(
        f"create or replace temp view loc as select * from read_parquet('stage/{st}.locations')"
    )
    points = {z: v for (s, z), v in post.items() if st == s}
    bycity = defaultdict(list)
    grid = defaultdict(list)
    for z, (city, y, x) in points.items():
        bycity[city.upper()].append(z)
        grid[int(y * 4), int(x * 4)].append(z)
    groups = defaultdict(list)
    seen = set()
    counts = Counter()
    kinds = Counter()
    stats = Counter()

    def add(z, city, r):
        if z not in points:
            options = bycity.get(city.upper(), [])
            if r[7] is not None:
                y, x = r[7:9]
                options = [
                    k
                    for i in range(int(y * 4) - 1, int(y * 4) + 2)
                    for j in range(int(x * 4) - 1, int(x * 4) + 2)
                    for k in grid[i, j]
                ]
                if options:
                    z = min(
                        options, key=lambda k: (points[k][1] - y) ** 2 + (points[k][2] - x) ** 2
                    )
            elif options:
                z = options[0]
            if z not in points:
                stats["unroutable"] += 1
                return
        unique = (r[0], r[1])
        if unique in seen:
            return
        seen.add(unique)
        r.append(z)
        groups[z[:3]].append((z, r))
        counts[r[0]] += 1
        kinds[r[2]] += 1
        stats["mapped" if r[7] is not None else "address_only"] += 1

    for z, city, row in sites(db, st):
        add(z, city, row)
    for z, city, row in osm(st):
        add(z, city, row)
    areas = {}
    byzip = {}
    for prefix, entries in groups.items():
        # Large metro areas use subregions so a common lookup remains bounded.
        entries.sort(key=lambda pair: (pair[0], pair[1][0], pair[1][1]))
        chunks = defaultdict(list)
        for z, row in entries:
            chunks[z[:4] if len(entries) > 24000 else prefix].append(row)
        for sub, rows in chunks.items():
            hashes = partition(rows, areas)
            for z in points:
                if z.startswith(sub):
                    byzip[z] = hashes
    if not byzip:
        raise ValueError(st + " has no routed records")
    routes = []
    for z, (city, y, x) in points.items():
        nearest = (
            z
            if z in byzip
            else min(byzip, key=lambda k: (points[k][1] - y) ** 2 + (points[k][2] - x) ** 2)
        )
        routes.append([z, city, st, y, x, byzip[nearest]])
    stats["records"] = sum(areas.values())
    print(st, dict(stats), dict(counts), flush=True)
    (OUT / (st + ".json")).write_bytes(packed([routes, areas, counts, kinds, stats]))


def setup():
    db = connect()
    db.execute(
        """create table retail as select distinct npi,zip from read_csv('stage/retail.csv',header=true,all_varchar=true)"""
    )
    db.execute(
        """create table hospitals as select "Facility ID" id,"Facility Name" as name,Address street,"City/Town" city,State,"ZIP Code" zip,"Telephone Number" phone from read_csv('inputs/xubh-q36u.csv',all_varchar=true,header=true)"""
    )
    return db


def finish():
    routes = []
    areas = {}
    sources, kinds, stats = Counter(), Counter(), Counter()
    for st in STATES:
        r, a, s, k, t = json.loads((OUT / (st + ".json")).read_bytes())
        routes.extend(r)
        areas.update(a)
        sources.update(s)
        kinds.update(k)
        stats.update(t)
    if sum(areas.values()) != stats["records"] or min(kinds.values()) < 500 or len(kinds) != 7:
        raise ValueError(kinds)
    for key, floor in dict(
        cms=2700000, hospital=4900, retail=45000, npi=1000000, osm=50000
    ).items():
        if sources[key] < floor:
            raise ValueError(sources)
    route = put(dict(routes=routes, areas=areas, vocabulary=VOCAB))
    (OUT / "places.json").write_bytes(packed([r[:5] for r in routes]))
    meta = dict(
        version=1,
        country="US",
        built=datetime.now(timezone.utc).isoformat(),
        routing=route,
        counts=stats,
        sources=sources,
        kinds=kinds,
        inputs=json.loads(Path("inputs/releases.json").read_text()),
        attribution=Path(__file__).with_name("NOTICE.md").read_text(),
    )
    (OUT / "manifest.json").write_bytes(packed(meta))
    print(stats, sources, kinds, len(areas), flush=True)


if __name__ == "__main__":
    OUT.mkdir(exist_ok=True)
    if sys.argv[1:] == ["finish"]:
        finish()
    else:
        post = postal()
        db = setup()
        for st in sys.argv[1:] or STATES:
            build_state(st, post, db)
        if not sys.argv[1:]:
            finish()

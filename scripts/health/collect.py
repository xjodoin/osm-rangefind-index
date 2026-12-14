"""Combine public healthcare sites, retaining source IDs and contact provenance."""

from collections import defaultdict, Counter
import csv, gzip, io, json, math, re, sys, unicodedata, zipfile
from pathlib import Path
from urllib.parse import urlsplit
import duckdb
from professions import TERMS, SPECIALISTS, bc_services, classify, enrich
from registry import practices

CATEGORIES = {
    "pharmacy": "pharmacy",
    "hospital": "hospital specialty_hospital",
    "clinic": "clinic doctor doctors doctors_office walk_in_clinic urgent_care_clinic primary_care_or_general_clinic community_health_center public_health_clinic fertility_clinic dialysis_clinic",
    "family_doctor": "family_practice general_practitioner family_medicine",
    "specialist": "dermatology cardiology orthopedics orthopedic_surgery neurology urology ophthalmology psychiatry radiology allergy_and_immunology gastroenterology oncology rheumatology endocrinology hematology ear_nose_and_throat pulmonology pediatrician obstetrics_and_gynecology nephrology",
    "lab": "laboratory laboratory_testing medical_lab",
    "other": "dentist dental_clinic optician physiotherapist optometrist nursing_home hospice rehabilitation rehabilitation_center home_health_care physical_therapy occupational_therapy speech_therapy counselling psychotherapist midwife audiology audiologist podiatry",
}
TYPES = {word: t for t, words in CATEGORIES.items() for word in words.split()}
for key in TERMS:
    TYPES.setdefault(key, "specialist" if key in SPECIALISTS else "other")
TYPES.update(
    diagnostic_imaging="lab",
    ultrasound_imaging="lab",
    emergency_department="hospital",
    behavioral_or_mental_health_clinic="clinic",
    drugstore="pharmacy",
)
GENERIC = {
    "health_care",
    "medical_service",
    "medical_service_organization",
    "outpatient_care_facility",
    "specialized_health_care",
    "social_or_community_service",
    "social_and_human_service",
    "professional_service",
}
LABELS = dict(
    pharmacy="pharmacy pharmacie",
    hospital="hospital hopital",
    family_doctor="family doctor medecin famille generaliste",
    clinic="clinic clinique",
    specialist="specialist specialiste",
    lab="lab laboratory laboratoire",
    other="",
)
REGIONS = "alberta british-columbia manitoba new-brunswick newfoundland-and-labrador northwest-territories nova-scotia nunavut ontario prince-edward-island quebec saskatchewan yukon".split()


def norm(s):
    return " ".join(
        re.findall(
            "[a-z0-9]+",
            unicodedata.normalize("NFKD", s or "").encode("ascii", "ignore").decode().lower(),
        )
    )


def phone(s):
    digits = re.sub(r"\D", "", s or "")
    if re.fullmatch(r"1?[2-9]\d{2}[2-9]\d{6}", digits):
        return "+1" + digits[-10:]


def join(*parts):
    return ", ".join(str(p).strip() for p in parts if p)


def distance(a, b):
    return 111000 * math.hypot(
        a["lat"] - b["lat"], (a["lon"] - b["lon"]) * math.cos(math.radians(a["lat"]))
    )


def same(a, b):
    d = distance(a, b)
    if d > 140:
        return False
    x, y = a["details"], b["details"]
    p, q = x.get("phone"), y.get("phone")
    if a["type"] == "pharmacy" and p and p == q:
        return True
    if p and q and p != q:
        return False
    n, m = norm(a["name"]), norm(b["name"])
    if a["type"] in {"specialist", "family_doctor"} and n != m:
        return False
    if n == m and d <= 35 and not (x.get("address") and y.get("address")):
        return True

    def brand(name):
        return {w.removesuffix("s") for w in name.split()} - {
            "pharmacie",
            "pharmacy",
            "clinic",
            "clinique",
            "hospital",
            "hopital",
            "the",
            "de",
            "des",
            "du",
            "inc",
            "ltd",
            "dr",
            "le",
        }

    u, v = brand(n), brand(m)
    if not u or not v or not (u <= v or v <= u):
        return False
    left, right = [re.search(r"\d+", r.get("address", "")) for r in (x, y)]
    if left and right:
        return (
            left[0] == right[0]
            and d <= 80
            and bool(
                set(norm(x["address"]).split()[1:4]) & set(norm(y["address"]).split()[1:4])
            )
        )
    return d <= 45


class Directory:
    def __init__(self):
        self.rows = {}
        self.cells = defaultdict(list)
        self.counts = Counter()

    def nearby(self, t, row):
        a, b = int(row["lat"] * 500), int(row["lon"] * 250)
        for i in range(a - 1, a + 2):
            for j in range(b - 1, b + 2):
                yield from self.cells.get((t, i, j), ())

    def add(self, t, ref, name, lat, lon, address, aliases=(), **contact):
        if not t or not name or not name.strip() or not lat or not lon:
            return
        lat, lon = float(lat), float(lon)
        if not (41 < lat < 84 and -142 < lon < -52):
            return
        if ref in self.rows:
            return
        # Mapped parking operators and animal clinics can inherit human care tags.
        if re.search(
            r"\b(parking indigo|stationnement indigo|precise parklink|veterinary|"
            r"veterinaires?|animal hospital|animal clinic|hopital pour animaux)\b",
            norm(name),
        ):
            return
        if ref.startswith("ov:") and re.search(
            r"\b(glaxosmithkline|astrazeneca|pfizer canada|syndic|syndicat|employees union|fondation|foundation|auxiliary|wholesaler|ordre des|professional association)\b",
            norm(name),
        ):
            return
        if (
            norm(name) in {norm(t), "dentist", "doctor", "doctors"}
            and not address
            and not contact.get("phone")
        ):
            return
        self.counts[ref.split(":")[0]] += 1
        details = {"sources": [ref]}
        if address:
            details["address"] = address
        if phone(contact.get("phone")):
            details["phone"] = phone(contact["phone"])
        site = contact.get("website") or ""
        if re.match(r"^https?://[\w.-]+(?:/|$)", site, re.I) and urlsplit(site).hostname:
            details["website"] = site
        if contact.get("hours"):
            details["opening_hours"] = contact["hours"]
        if re.fullmatch(r"[^@\s]+@[^@\s]+\.[^@\s]+", contact.get("email") or ""):
            details["email"] = contact["email"]
        row = dict(
            type=t,
            id=ref,
            name=name.strip(),
            lat=lat,
            lon=lon,
            details=details,
            aliases=[LABELS[t], *[x for x in aliases if x]],
        )
        key = contact.get("professional")
        if not key and t == "pharmacy":
            key = "pharmacy"
        if not key and t == "family_doctor":
            key = "family_practice"
        if not key and t == "lab":
            key = "laboratory"
        enrich(row, key)
        if ref.startswith("nppes:"):
            self.rows[ref] = row
            return
        matches = [r for r in self.nearby(t, row) if same(row, r)]
        if len(matches) == 1:
            old = matches[0]
            if (
                key
                and old["details"].get("discipline")
                and details.get("discipline") != old["details"]["discipline"]
                and t in ("specialist", "other")
            ):
                self.rows[ref] = row
                self.cells[t, int(lat * 500), int(lon * 250)].append(row)
                return
            old["aliases"].extend([name, *row["aliases"]])
            prior = old["details"]
            prior["sources"].append(ref)
            for k, v in details.items():
                if k not in prior:
                    prior[k] = v
            return
        self.rows[ref] = row
        self.cells[t, int(lat * 500), int(lon * 250)].append(row)


def provincial(d, folder):
    for r in csv.DictReader((folder / "bc.csv").open(encoding="utf-8-sig")):
        street = " ".join(
            r[k]
            for k in ["STREET_NUMBER", "STREET_NAME", "STREET_TYPE", "STREET_DIRECTION"]
            if r[k]
        )
        d.add(
            "pharmacy",
            "bc:" + r["LC_REFERENCE"],
            r["RG_NAME"],
            r["LATITUDE"],
            r["LONGITUDE"],
            join(street, r["CITY"], "BC", r["POSTAL_CODE"]),
            phone=r["PHONE_NUMBER"],
            website=r["WEBSITE"],
            hours=r["HOURS"],
            email=r["EMAIL_ADDRESS"],
        )
    for r in csv.DictReader((folder / "qc.csv").open(encoding="utf-8-sig")):
        t = (
            "hospital"
            if "Oui" in [r["CHSGS"], r["CHPSY"]]
            else "clinic" if r["CLSC"] == "Oui" else "other"
        )
        d.add(
            t,
            "qc:" + r["INSTAL_COD"],
            r["INSTAL_NOM"],
            r["LATITUDE"],
            r["LONGITUDE"],
            join(r["ADRESSE"], r["MUN_NOM"], "QC", r["CODE_POSTA"]),
            [r["ETAB_NOM"], r["INSTAL_N_1"]],
        )
    for feature in json.loads((folder / "on.json").read_text()):
        r, g = feature["attributes"], feature.get("geometry") or {}
        kind = r["SERVICE_TYPE"]
        t = {
            "Hospital": "hospital",
            "Pharmacy": "pharmacy",
            "Licensed Lab and Specimen Collection Centre": "lab",
            "Family Health Team": "family_doctor",
            "Integrated Community Health Services Centre": "clinic",
            "Community Health Centre": "clinic",
            "Nurse Practitioner-Led Clinic": "clinic",
            "Midwifery Clinic": "clinic",
            "Indigenous Primary Health Care Organization": "clinic",
        }.get(kind, "other")
        d.add(
            t,
            "on:" + str(r["OGF_ID"]),
            r["ENGLISH_NAME"] or r["FRENCH_NAME"],
            g.get("y"),
            g.get("x"),
            join(
                r["ADDRESS_LINE_1"], r["ADDRESS_LINE_2"], r["COMMUNITY"], "ON", r["POSTAL_CODE"]
            ),
            [kind, r["FRENCH_NAME"], r["ENGLISH_NAME_ALT"], r["FRENCH_NAME_ALT"]],
            professional={
                "Nurse Practitioner-Led Clinic": "nurse_practitioner",
                "Midwifery Clinic": "midwifery",
                "Mental Health and Addiction Organization": "mental_health",
            }.get(kind),
        )


SPECIALTIES = {
    "cardiology": "cardiologie cardiologue",
    "dermatology": "dermatologie dermatologue",
    "psychiatry": "psychiatrie psychiatre",
    "neurology": "neurologie neurologue",
    "radiology": "radiologie radiologue",
    "oncology": "oncologie oncologue",
    "ophthalmology": "ophtalmologie ophtalmologiste",
    "urology": "urologie urologue",
    "dental_clinic": "dentist dentiste dentaire",
    "physical_therapy": "physiotherapie physiotherapy",
}


def overture(d, folder):
    db = duckdb.connect(config={"threads": 4, "memory_limit": "2GB"})
    rows = db.execute(
        """select id,names.primary,bbox.ymin,bbox.xmin,addresses[1],taxonomy.primary,
                          phones[1],websites[1],emails[1]
        from read_parquet(?) where addresses[1].country='CA' and confidence>=0.75
        and (operating_status is null or operating_status='open')
        and len(sources)>0 and len(list_filter(sources, lambda x: x.license is distinct from 'CDLA-Permissive-2.0'))=0
        and taxonomy.primary in (select unnest(?)) order by confidence desc,id""",
        [str(folder / "*.parquet"), sorted(set(TYPES) | GENERIC)],
    ).fetchall()
    for ov_id, name, lat, lon, a, category, p, w, e in rows:
        key = classify(norm(name), category)
        if category in GENERIC:
            if not key:
                continue
            category = key
        if key in SPECIALISTS and TYPES[category] == "clinic":
            category = key
        if (
            category in SPECIALTIES
            and TYPES[category] == "specialist"
            and any(
                other != category
                and set(norm(name).split()).intersection(words.split() + [other])
                for other, words in SPECIALTIES.items()
            )
        ):
            continue
        d.add(
            TYPES[category],
            "ov:" + ov_id,
            name,
            lat,
            lon,
            (
                join(
                    a["freeform"],
                    a["locality"],
                    (a["region"] or "").removeprefix("CA-"),
                    a["postcode"],
                )
                if a["freeform"]
                else ""
            ),
            [category, a["locality"]],
            professional=key,
            phone=p,
            website=w,
            email=e,
        )


def osm(d, root):
    for region in REGIONS:
        file = root / region / "data/osm-enriched-places.jsonl.gz"
        if not file.exists():
            file = root / (region + ".gz")
        with gzip.open(file) as src:
            for line in src:
                if not any(
                    tag in line
                    for tag in (b'"amenity"', b'"healthcare"', b'"optician"', b'"pharmacy"')
                ):
                    continue
                r = json.loads(line)
                category = r.get("type")
                if category not in TYPES:
                    continue
                info = r.get("details") or {}
                # Known conflicting listing. Do not propagate the disputed phone.
                number = None if r["id"] == "node/11146555784" else info.get("phone")
                d.add(
                    TYPES[category],
                    "osm:" + r["id"],
                    r.get("name"),
                    r["lat"],
                    r["lon"],
                    r.get("address"),
                    [category, r.get("city"), info.get("brand"), *(r.get("aliases") or [])],
                    professional=classify(norm(r.get("name")), category),
                    phone=number,
                    website=info.get("website"),
                    hours=info.get("opening_hours"),
                    email=info.get("email"),
                )


def corroborate(d, folder):
    # ODHF 1.1 is historical. Only fill missing postcodes for matching sites.
    with zipfile.ZipFile(folder / "odhf.zip") as z:
        stream = z.open(next(n for n in z.namelist() if n.lower().endswith(".csv")))
        for r in csv.DictReader(io.TextIOWrapper(stream, encoding="cp1252", errors="replace")):
            if not (r["latitude"] and r["longitude"] and r["postal_code"]):
                continue
            loc = dict(lat=float(r["latitude"]), lon=float(r["longitude"]))
            for t in LABELS:
                for row in d.nearby(t, loc):
                    if distance(row, loc) > 30 or norm(row["name"]) != norm(r["facility_name"]):
                        continue
                    detail = row["details"]
                    if detail.get("address") and not re.search(
                        r"[A-Z]\d[A-Z] ?\d[A-Z]\d", detail["address"], re.I
                    ):
                        detail["address"] = join(detail["address"], r["postal_code"])
                        detail["sources"].append("odhf:" + r["index"])
                        d.counts["odhf"] += 1


if __name__ == "__main__":
    folder, root = map(Path, sys.argv[1:3])
    d = Directory()
    provincial(d, folder)
    overture(d, folder)
    osm(d, root)
    bc_services(d, folder, norm, join)
    corroborate(d, folder)
    practices(d, folder, norm)
    for row in d.rows.values():
        row["aliases"] = list(dict.fromkeys(row["aliases"]))
    print(d.counts, Counter(r["type"] for r in d.rows.values()), file=sys.stderr)
    if any(
        d.counts[k] < v
        for k, v in dict(on=10000, qc=1400, bc=1200, ov=45000, osm=10000, nppes=70).items()
    ):
        raise ValueError("Incomplete source coverage")
    for row in d.rows.values():
        print(json.dumps(row, ensure_ascii=False))

"""Bilingual site and practitioner vocabulary. Labels describe services, not licensure."""

import re
import unicodedata
from pathlib import Path
from registry import BC_SOURCES
import csv, io

TERMS = {}
SPECIALISTS = set()
specialist = False
for line in Path(__file__).with_suffix(".psv").read_text().splitlines():
    if line == "!specialist":
        specialist = True
        continue
    keys, en, fr, aliases = line.split("|")
    for key in keys.split():
        TERMS[key] = (en, fr, aliases)
        if specialist:
            SPECIALISTS.add(key)

# Explicit profession terms in practice names may be more specific than the
# category. Do not classify every nutrition service as a registered dietitian.
NAME_RULES = {
    "dietitian": r"dietitian|dietician|dietetiste|dieteticien(?:ne)?",
    "social_worker": r"social work(?:er)?|travail social|travailleur social|travailleuse sociale|msw|lcsw",
    "nurse_practitioner": r"nurse practitioner|infirmier(?:e)? praticien(?:ne)?|ipspl",
    "registered_nurse": r"registered nurse|infirmier(?:e)? autorisee?",
    "practical_nurse": r"practical nurse|infirmier(?:e)? auxiliaire",
    "midwife": r"midwives|midwife|sage femme|sages femmes",
    "occupational_therapy": r"occupational therap(?:ist|y)|ergotherap(?:ie|eute)",
    "psychology": r"psychologist|psychologue|psychologie|psychology",
    "neuropsychology": r"neuropsycholog(?:ist|ue|ie|y)",
    "psychotherapist": r"psychotherap(?:ist|eute|ie|y)",
    "speech_therapy": r"speech language pathologist|orthophoniste|orthophonie",
    "kinesiology": r"kinesiolog(?:ue|ist|ie|y)",
    "respiratory_therapy": r"respiratory therapist|inhalotherapeute",
    "denturist": r"denturist|denturologiste",
    "athletic_therapy": r"athletic therap(?:y|ist)|therapeute du sport",
    "physician_assistant": r"physician assistant|adjoint(?:e)? au medecin",
}


def folded(value):
    return " ".join(
        re.findall(
            "[a-z0-9]+",
            unicodedata.normalize("NFKD", value).encode("ascii", "ignore").decode().lower(),
        )
    )


# Prefer precise compound terms over their parent discipline, and avoid
# matching e.g. a lone "cardiologist" as pediatric cardiology.
for key in sorted(SPECIALISTS):
    en, fr, aliases = TERMS[key]
    names = [folded(en), folded(fr)]
    if "_" not in key:
        names.extend(
            folded(word)
            for word in aliases.split()
            if len(word) > 7 and word.endswith(("ologist", "iatrist", "logue", "ologiste"))
        )
    NAME_RULES[key] = "|".join(names)
PATTERN = re.compile(
    r"\b(?:" + "|".join(f"(?P<{key}>{rule})" for key, rule in NAME_RULES.items()) + r")\b"
)


def classify(name, category):
    match = PATTERN.search(name)
    if match and (
        category not in TERMS
        or category
        in (
            "nutrition_service",
            "nursing",
            "mental_health",
            "doctors_office",
            "counseling",
            "clinic",
            "doctor",
            "doctors",
            "physical_therapy",
            "psychology",
            "psychotherapy",
        )
    ):
        return match.lastgroup
    return category if category in TERMS else None


def enrich(row, key):
    if key not in TERMS:
        return
    en, fr, words = TERMS[key]
    row["aliases"].extend([en, fr, words])
    row["details"].setdefault("discipline", {"en": en, "fr": fr})


BC_TYPES = {
    "healthlinkbc-mhsu-health-services.csv": ("other", "mental_health"),
    "hlbc_hospitals.csv": ("hospital", "hospital"),
    "hlbc_emergencyrooms.csv": ("hospital", "emergency_department"),
    "hlbc_immunizationclinics.csv": ("clinic", "immunization"),
    "hlbc_labs.csv": ("lab", "laboratory_testing"),
    "hlbc_walkinclinics.csv": ("clinic", "walk_in_clinic"),
}


def bc_services(directory, folder, norm, join):
    for filename in BC_SOURCES:
        kind, category = BC_TYPES[filename]
        seen = set()
        raw = (folder / filename).read_bytes()
        try:
            text = raw.decode("utf-8-sig")
        except UnicodeDecodeError:
            text = raw.decode("cp1252", errors="replace")
        with io.StringIO(text) as stream:
            for r in csv.DictReader(stream):
                name = r["RG_NAME"]
                address = " ".join(
                    r[k]
                    for k in ("STREET_NUMBER", "STREET_NAME", "STREET_TYPE", "STREET_DIRECTION")
                    if r[k]
                )
                service = r["SV_NAME"]
                if (
                    not address
                    or not r["LATITUDE"]
                    or not r["LONGITUDE"]
                    or not r["LC_REFERENCE"]
                ):
                    continue
                if re.search(
                    r"safe ?house|shelter|transition house|confidential|undisclosed",
                    norm(join(name, service, address)),
                ):
                    continue
                ref = f"bc-{category}:" + r["LC_REFERENCE"]
                if ref in seen:
                    continue
                seen.add(ref)
                directory.add(
                    kind,
                    ref,
                    name,
                    r["LATITUDE"],
                    r["LONGITUDE"],
                    join(address, r["CITY"], "BC", r["POSTAL_CODE"]),
                    [service, category],
                    professional=category,
                    phone=r["PHONE_NUMBER"],
                    website=r["WEBSITE"],
                    hours=r["HOURS"],
                )
        if not seen:
            raise ValueError("Empty BC directory " + filename)

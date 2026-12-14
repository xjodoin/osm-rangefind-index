"""Measure aggregate US name and bilingual retrieval via the TakeCare API search code."""

from account.services import rangefind_us as us

PAIRS = [
    ("cardiologist", "cardiologue", "cardiology"),
    ("dentist", "dentiste", "dentist"),
    ("psychiatrist", "psychiatre", "psychiatry"),
    ("family doctor", "médecin de famille", "family_practice"),
    ("nurse practitioner", "infirmière praticienne", "nurse_practitioner"),
]
ZIPS = "33130 02114 10016 90017 60611 77030 94115 98101 30303 75201".split()


def main():
    _, zips, areas, vocab, _ = us._routing()
    total = exact = provider = shared = 0
    for zipcode in ZIPS:
        lat, lon, keys = zips[zipcode]
        p = (lat, lon)
        block = us._load((keys[0], areas[keys[0]]))
        sample = [r for r, *_ in block if r[0] in ("cms", "npi") and r[-1] == zipcode]
        for en, fr, code in PAIRS:
            ids = [
                {
                    r["id"]
                    for r in us.search(q, p)
                    if r["details"]["discipline"]["en"] == vocab[code][0]
                }
                for q in (en, fr)
            ]
            shared += bool(ids[0] & ids[1])
        for r in sample[:: max(1, len(sample) // 30)][:30]:
            results = us.search(r[4], p)
            expected = "us:" + r[0] + ":" + r[1]
            exact += any(hit["id"] == expected for hit in results)
            provider += any(
                hit["id"].split("-")[0] == expected.split("-")[0] for hit in results
            )
            total += 1
    print(
        "Sampled records",
        total,
        "provider hits",
        provider,
        "site hits",
        exact,
        "bilingual pairs",
        shared,
        "of",
        len(ZIPS) * len(PAIRS),
    )


if __name__ == "__main__":
    main()

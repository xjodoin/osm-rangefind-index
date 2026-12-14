# Canada resource validation, December 14, 2026

57,765 searchable listings from OSM, Overture Places 2026-11-18.0, Québec
M02, Ontario MOHSERLO and HealthLink BC. Statistics Canada ODHF v1.1 supplied
49 corroborating postcodes. Listings can represent practices and teams.
Source IDs and linked duplicates are retained in details.sources.

| Type | Listings | First authenticated request (ms) |
|---|---:|---:|
| Pharmacy | 15,407 | 79.8 |
| Family doctor | 1,386 | 35.3 |
| Hospital | 3,104 | 37.2 |
| Clinic | 9,306 | 310.9 |
| Specialist | 723 | 35.8 |
| Lab | 1,682 | 36.9 |
| Other | 26,157 | 130.7 |

Local Django test client, test PostGIS database, authenticated synthetic
staff user. One initial request per type with an empty partition cache, then
ten repetitions of each query. The 70 warm calls had a median of 27.0 ms and a
95th percentile of 34.8 ms. Excludes transport, browser rendering and the 250 ms
typing delay. The cold requests include file reads and first record imports.
No simultaneous load test or live Azure or Google comparison was run.

## Pharmacy field coverage

The original OSM sample used the nearest 20 pharmacies within 10 km of each
of Montréal, Laval, Québec City, Toronto and Vancouver. The last row below
uses the top 20 results per city for the category query pharmacy with the
same centres, including ranking and completeness adjustments.

| Sample | N | Address | Phone | Website | Hours | Email | Fax |
|---|---:|---:|---:|---:|---:|---:|---:|
| Original | 100 | 55 | 25 | 40 | 46 | 1 | 0 |
| Same OSM IDs retained | 99 | 84 | 74 | 83 | 47 | 33 | 0 |
| New top results | 100 | 91 | 78 | 83 | 31 | 32 | 0 |

The excluded OSM entry was named only “pharmacy” and lacked contact details
and address. All 99 retained IDs appeared in the top ten when queried by
their original name at the matched site coordinates. This tests retrieval,
not GPS accuracy. The counts measure presence, not verified accuracy, and
do not establish nationwide completeness. Specialist and family practice
categories have sparse coverage. Missing hours cannot establish opening status.

To repeat from GreyBox-A with the frozen local sample, run

```sh
PYTHONPATH=. .venv/bin/python ../osm-rangefind-index/scripts/health/benchmark.py rangefind-health ../osm-rangefind-index/work/health-evaluation/baseline.ndjson
```

## Bilingual professional search, 2026-12-14

The CDN snapshot built at 18:14:02 UTC contains 88,652 Canadian listings.
77,017 have bilingual discipline labels. The 176 vocabulary entries cover
professions, specialties and service categories, with 106 distinct English
labels represented. Results include sites and organizations. Only 149 rows
are individual NPPES practitioners with matched Canadian business locations.

- Across the 20 English/French pairs in benchmark_professions.py the previous
  index returned candidates for 33 of 40 searches, with seven pairs sharing
  a listing anywhere in the candidate set. The new snapshot returned 40 of
  40 and all 20 pairs shared a listing with the expected discipline in the
  top ten near Montréal. Of 381 returned rows, 366 had the exact expected
  label. This tests internal label consistency, not independent verification
  of clinical services, proximity, active registration or availability.
- All 149 individual entries were retrievable in the top ten by full name
  at their own practice coordinates. This measures retrieval only.
- 99 of 100 frozen OSM pharmacy listings were found by original name in
  the top ten at matched coordinates. The fresh five-city sample of 100
  returned 91 addresses, 81 phone numbers, 84 websites, 31 opening hours
  and 32 emails. Opening hours remain less common than in the original
  sample (46 of 100).

## Named listings, 2026-12-14 at 18:31 UTC

The new CDN snapshot has 90,217 listings. Of 1,714 named records,
149 are from NPPES, 142 from Transport Canada and 1,423 from
ClinicalTrials.gov. Ontario increased from 91 to 941 and Québec from
23 to 394. There are 1,640 distinct normalized names. Neither a name
nor a name and site pair is guaranteed to uniquely identify a person.

With the TakeCare API ranking from 0796b37e6, all 1,714 published
records appeared in the top ten by their indexed names, both with
and without coordinates. The 20 bilingual pairs retained their shared
top-ten match. These are retrieval tests using the indexed names.
They do not measure population recall or validate affiliations.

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

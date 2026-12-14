# US healthcare directory v1

The weekly job runs on Thursday at 03:15 America/Montreal, separately from
the Canadian job. It uses the index host's Python 3.12 health environment,
DuckDB, gzip, unzip, awk and a staging directory under work/health. Allow
at least 45 GiB free. Upstream OSM, GeoNames and OpenAddresses snapshots
come from the host's main regional updater. CMS releases are discovered
on each run. See [attribution and sources](NOTICE.md).

Run from the repository root on the index host.

```sh
PYTHONPATH=scripts/health work/health/venv/bin/python -m unittest discover -s scripts/health/us
sudo install -m644 deploy/systemd/osm-rangefind-health-us.* /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now osm-rangefind-health-us.timer
systemctl list-timers osm-rangefind-health-us.timer
```

Run an immediate refresh with `sudo systemctl start osm-rangefind-health-us.service`.
Check the journal and the timestamp at [the published manifest](https://osm.rangefind.dev/us/health/manifest.json).
Two hourly retries are configured. A failed download, input validation,
coverage check, digest check or competing publication prevents manifest
promotion. Uploads are immutable. The manifest is written last. A corrective
refresh produces a new timestamp. Never put TakeCare records into these files.

## Format and coverage

The manifest refers to a SHA-256-addressed gzip JSON routing table. Its
routes contain ZIP, city, state, latitude, longitude and a list of area
digests. The areas map gives expected record counts and vocabulary maps
codes to English and French labels and synonyms. The public places.json
is a separate static list containing just the first five route fields.
Each compressed area stores ordered arrays of source, source key, type,
discipline, display name, address, business phone, latitude, longitude,
facility, match quality and routing ZIP. Quality 0 is OSM, 1 is civic and
ZIP, 2 is civic and city when reference ZIP is absent. Null coordinates
mean address only. A routing ZIP is not necessarily a mailing ZIP.
Routing is local to the server and intentionally limits reads to nearby
areas. There is no national full-name scan per keystroke.

Eligible CMS practitioners have active NPPES IDs. Additional NPPES
individuals require an explicit recognized credential. Organization
classifications use retail network matches or business-name evidence.
Addresses and names are not independent confirmation of practice status.
One clinician may have many sites and several sources may describe one
facility. Coverage includes all states, DC and Puerto Rico.

## Initial verification, 2026-12-14

The remote release contains 5,676,742 records including 3,355,625 distinct
individual NPIs. 3,104,763 records have coordinates. 2,571,979 retain
addresses without a pin. 811 records could not be routed and were omitted.
In the three pilot states the reference clinician file yielded 78,438
distinct geocoded NPIs in FL, 40,022 in MA and 76,660 in NY before the
final active-provider filter, compared with 71,811, 40,012 and 76,499
in the earlier pilot.

From the companion GreyBox-A branch, run
`PYTHONPATH=. .venv/bin/python ../osm-rangefind-index/scripts/health/us/benchmark_us.py`.
The script samples up to 30 indexed clinician records per ZIP, queries
by full name near the ZIP point and checks the first ten results. Ten
urban ZIPs yielded 300/300 NPIs, 292/300 precise office records and
50/50 English/French pairs with a shared top-ten result. This measures
retrievability of indexed names, not population recall, clinical accuracy
or rural coverage.

## US address enrichment

After the weekly provider build, normalize public practice addresses and
reuse points for a single matching house, street, city, state and ZIP.
The point passes use regional OpenAddresses and OSM, the latest DOT NAD
text archive (cached by blob ID), and Overture's newest public-domain US
addresses. State and municipal data enter through those feeds. The NAD
archive requires unzip with Deflate64 support. Retain the cache files
under work/health between runs. Overture and provider staging are temporary.

Census receives batches of up to 9,500 unique public practice addresses
and per-batch row numbers. Names, phone numbers, NPIs and user searches
are excluded. Responses including unsuccessful matches expire after 90
days. Ties, street changes in non-exact responses, mismatched numbers and
conflicting points remain unresolved. Some institutions use special ZIPs.
Use a unique same-city address or constrained nearby address variant for
these, and label relaxed matches as approximate. ZIP centroids only route
queries and bound candidate distances.

Field 10 (zero-based) carries the method. Codes 0 through 6 are OSM,
OpenAddresses by ZIP, OpenAddresses by city, shared site, normalized
OpenAddresses, DOT NAD and Overture respectively. Code 7 is a Census
street estimate. Codes 8 and 9 are approximate OpenAddresses and shared
locality matches. A null coordinate pair means address only. See the
manifest's quality histogram for actual counts. A decrease in overall
coordinate coverage of more than one percentage point blocks promotion.

### Enriched build, 2026-12-14

Of 5,676,742 listings, 4,542,918 have point matches, 470,031 use Census
street estimates, 178,593 use approximate site matches and 485,200 have
no coordinates. This is 91.45% with any coordinates and 80.03% with
point matches. The original 3,104,763 coordinates were preserved.
In the initial backfill 88,285 sites had both a Census estimate and a
point match. Median separation was 66 m, p95 312 m and p99 791 m.
These are distances between sources on their overlap. They do not
measure accuracy for the remaining estimate-only listings.

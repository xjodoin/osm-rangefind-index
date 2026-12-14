# Canadian resource refresh

The health service runs Wednesdays at 03:15 in Montréal. The persistent timer
catches up after downtime. Failed runs retry twice at hourly intervals.
The existing weekend OSM updater remains responsible for acquiring regional
data. This service scans all 13 finalized Canadian exports read-only and fails
if a file changes during the scan. The service has its own lock and staging area.

Each run fetches Québec M02, HealthLink BC, Ontario MOHSERLO and the Statistics
Canada ODHF v1.1 archive, and discovers the latest numbered Overture release.
The Overture download uses S3 bounding boxes and conditional range requests.
Only CDLA-Permissive-2.0 records with confidence at least 0.75 and no reported
closure are eligible. Review upstream schema and licensing changes when observed.
ODHF is historical and only supplies corroborated postcodes. A new ODHF edition
requires review of its schema and URL. Public directories can lag real-world
changes and do not establish opening status, credentials or clinical contacts.
See [the notices](NOTICE.md) and [baseline results](RESULTS.md).

## Index host

Use Linux, Python 3.12, GNU tools and the installed Rust indexer. Run from
/srv/osm-rangefind-index as the ubuntu service user. Allow at least 6 GB free.
The Python collectors stream JSON lines into `osm-indexer health`. The
reference JavaScript encoder is only needed for compatibility tests.

```sh
python3 -m venv work/health/venv
work/health/venv/bin/python -m pip install -r scripts/health/requirements.txt
work/native/osm-indexer health --help
work/health/venv/bin/python -m unittest discover -s scripts/health
sudo install -m644 deploy/systemd/osm-rangefind-health.* /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now osm-rangefind-health.timer
sudo systemctl start osm-rangefind-health.service
journalctl -u osm-rangefind-health.service -n 30
```

The service validates all seven compressed partitions, checksums, counts,
attribution and schema before switching work/health/current. A drop over 15%
in any type blocks activation pending inspection. Input hashes are in
manifest.json. The previous release stays under work/health/releases. To
roll back, stop the timer and service and atomically repoint current to that
release. Consumers reject older build timestamps, so roll back each affected
consumer locally too. Preserve the notices when distributing data.

## TakeCare

TakeCare reads [the remote manifest](https://osm.rangefind.dev/canada/health/manifest.json).
Fetch each partition from the same directory using its SHA-256 hex digest
followed by `.json.gz`. Verify the compressed bytes before decompressing.
Clients can retain a verified partition during network outages. The manifest
includes attribution and licence text. No local mount or SSH sync is needed.

The weekly job reads R2 credentials from the index host's existing .env after
validation. Only publish public directory records. Never add TakeCare database
records, patient data or queries to this pipeline. The publisher checks every
uploaded partition before a conditional manifest write. To retry a failed
publication without downloading the sources again, load the R2 environment
and run `work/health/venv/bin/python scripts/health/publish.py work/health/current`.
A rollback of the local symlink does not replace the public manifest. Rebuild
the corrected inputs with a fresh timestamp to promote a replacement.

Run against the local test database from GreyBox-A to verify all resource types.

```sh
TEST_RANGEFIND_HEALTH=1 python manage.py test account.tests.tests_commonresource account.tests.tests_patientresource --keepdb --noinput
```

## Professional search

The weekly refresh also fetches the six HealthLink BC files in
`bc_sources.json` and extracts Canadian individual practice addresses
from the latest monthly CMS NPPES V2 file. Allow additional space for the
compressed CMS archive. An active entry needs a recognized credential,
a matching postal code, civic number and street token at a known site,
and geographically consistent matches. Contacts are never copied from
the site to an individual. The upstream registry is US-based and misses
most Canadian providers. No provincial regulator login or restricted
provider registry is used. See [source notices](NOTICE.md).

`professions.psv` contains category keys, English and French display names
and searchable aliases. The marker separates specialist categories.
Service labels can be derived from site names and categories. Only
individual registry rows carry the practitioner flag. Never use a service
match to infer a particular practitioner's specialty or availability.

To benchmark a frozen release from GreyBox-A, supply a directory with
manifest.json and the seven files named by type, e.g. other.json.gz.
The professional benchmark verifies the manifest hashes before ranking.

```sh
PYTHONPATH=. python ../osm-rangefind-index/scripts/health/benchmark_professions.py "$SNAPSHOT"
PYTHONPATH=. python ../osm-rangefind-index/scripts/health/benchmark.py "$SNAPSHOT" "$BASELINE"
```


## Additional named listings

The weekly collector walks Transport Canada's public designated marine
examiner directory with one request at a time. A full postal code, street
token and matching civic number connect the office to a geocoded address.
The source address determines the location. No affiliation with the
business sharing that address is implied.

The ClinicalTrials.gov API supplies active Canadian trial sites. Only
investigators explicitly recorded at a Canadian site or principal
investigators of a single-site study with reported clinical credentials
are eligible. Site matches require a full postal code, city and facility
name evidence. Clinical research locations carry study_site_only and a
bilingual address prefix. Do not interpret them as patient appointments,
registration checks or practice locations. See [source terms](NOTICE.md).

After the native base build, people.py appends these roles to the other
partition, updates the prefix postings, records input digests and the
ClinicalTrials.gov source timestamp, and enforces size and coverage checks.
Run it only once against a fresh base. Failed collection or validation
stops promotion and leaves the last published manifest available.

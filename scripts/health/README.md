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

Use Linux, Python 3.12, GNU tools and Node 22 or newer. Run from
/srv/osm-rangefind-index as the ubuntu service user. Allow at least 6 GB free.
Install the matching Rangefind module from revision 132341e or later until the
published package exports buildResourceIndex.

```sh
python3 -m venv work/health/venv
work/health/venv/bin/python -m pip install -r scripts/health/requirements.txt
install -m644 ../rangefind/src/integrations/osm/resource_index.js work/health/resource_index.mjs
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

Mount the full directory read-only at RANGEFIND_HEALTH_DIR or use the SSH
pull client from the index checkout. Use a private, dedicated data directory.
The client requires an existing known host and noninteractive key access.
It checks the manifest first and downloads only changed releases. It retains
the previous release and backs up regular files under before-sync on conversion.
The following commands use a shell variable INDEX_HOST for the SSH destination.

```sh
remote="$INDEX_HOST:/srv/osm-rangefind-index/work/health/current"
python3 scripts/health/sync.py "$remote" ../GreyBox-A/rangefind-health
# Optional macOS login agent, every six hours while logged in
python3 scripts/health/install-macos.py "$remote" ../GreyBox-A/rangefind-health
launchctl print "gui/$(id -u)/dev.rangefind.health-sync"
```

The agent copies the client to ~/Library/Application Support/Rangefind and
logs to ~/Library/Logs/dev.rangefind.health-sync.log. Rerun the installer to
change the destination or update the client. To remove it, boot out the agent
with launchctl and remove ~/Library/LaunchAgents/dev.rangefind.health-sync.plist.

Run against the local test database from GreyBox-A to verify all resource types.

```sh
TEST_RANGEFIND_HEALTH=1 python manage.py test account.tests.tests_commonresource account.tests.tests_patientresource --keepdb --noinput
```

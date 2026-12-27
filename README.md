# osm-rangefind-index

Scheduled pipeline that builds a **sharded [Rangefind](../rangefind) OSM
index** (one shard per Geofabrik region, exact cross-shard scoring via a
frozen scoring-stats artifact) and publishes it **incrementally to Cloudflare
R2** — designed to run on a server that is only idle at night and on
weekends. The same PBF pass also publishes static, range-addressed road graphs
for client-only routing, travel-time matrices, and itinerary planning.

The scheduled job and R2 garbage collector run as a single Rust executable.
It reads PBFs directly, imports address sources, builds road graphs, writes
search shards and routing tables, publishes to R2 and refreshes the Canadian
place list. The standalone binary contains the encoders and the R2 client.
The systemd launcher loads the environment, sets scheduling priority and
redirects logs before handing control to the executable.

## Setup

Build with stable Rust and a C toolchain for bundled SQLite and libdeflate.
The lockfile pins the Rangefind 2.0.1 Rust reader and analysis code from crates.io.

```sh
cargo build --locked --release --manifest-path native/Cargo.toml
mkdir -p work/native
install -m 0755 native/target/release/osm-indexer work/native/osm-indexer.next
mv work/native/osm-indexer.next work/native/osm-indexer
cp -n .env.example .env
chmod 600 .env
# Fill in R2 credentials before publishing.
scripts/nightly.sh --help
```

The launcher uses `OSM_INDEXER_BIN` when set, then the installed executable,
then the local release build. A missing executable is an error.

## Optional address and postal authorities

The OSM corpus can be augmented by any licensed civic-address or postal-code
authority without adding a server-side search dependency. Copy
`address-sources.example.json` to `address-sources.json` (or set
`ADDRESS_SOURCES_CONFIG`) to enable sources. The included production example
combines current OpenAddresses civic addresses worldwide with GeoNames postal
centroids and its denser Canadian postal file. Create a free OpenAddresses API
token and set `OPENADDRESSES_TOKEN`; the token is used only for authenticated
downloads and is never placed in index state, manifests, or logs.

The configuration is provider-neutral: ordinary files declare a URL, compression,
CSV/TSV field mapping, defaults, attribution, applicable region groups, and an
optional explicit or coordinate-based shard partition. The built-in
`openaddresses-batch` provider consumes the live normalized address catalog as
bounded per-source gzip jobs instead of staging the roughly 72 GB global ZIP.
Four jobs run concurrently by default (`partitionConcurrency`, configurable
from 1–16), each producing isolated shard fragments. Completed fragments are
committed in deterministic source order as concatenated gzip members. A small
write-ahead checkpoint truncates an interrupted append before resume, so a
crash cannot duplicate records and disk use stays close to the compressed
regional output. A worldwide file
downloads once into `work/address-sources/` and is converted in one pass to
canonical per-shard JSONL, avoiding hundreds of rescans. Every matching region
then streams its thin partition through the same enrichment engine. Code adapters can use the lower-level
async-record API for OpenAddresses GeoJSON, a national register, a database,
or an application-owned feed.

Sources are applied in configuration order. The engine:

- suppresses canonical civic duplicates against OSM and earlier providers;
- groups all samples for a country/postcode into one searchable postal result;
- records centroid, bounds, primary locality, aliases, sample/address counts,
  and source provenance;
- keeps residential records out of BM25, autocomplete, and map-browse lanes;
- includes source identity in each shard fingerprint, so a provider refresh
  rebuilds only affected shards;
- publishes every source attribution in the shard manifest.

OpenAddresses is particularly useful as an address provider. The integration
uses every current worldwide `addresses` job, assigns collision-safe IDs,
links each record back to its exact OpenAddresses source definition (where the
original publisher and license are declared), and derives the country from the
source namespace. Sources are refreshed weekly by default so a continuously
running indexer does not repartition the planet every night; change
`refreshIntervalHours` when a different cadence is appropriate. For a thin
postal-only layer, GeoNames remains substantially cheaper. Spatial partitioning
uses Geofabrik ISO country and subdivision metadata before falling back to
coverage boxes. This avoids safe-to-eliminate cross-border and state/province
duplication while retaining bbox overlap for regions without authoritative
codes, including antimeridian-spanning regions.

The native runner can build two small regions at a time. Each region
shares a single downloaded PBF across all enabled profiles. Address workers and R2 transfers have bounded
parallelism. The launcher defaults to `ADDRESS_CANDIDATE_CACHE=0` to avoid
a second compressed copy of civic data. This trades some CPU for disk
space. After a successful enrichment it retires that region's old candidate
cache. Enable it explicitly on hosts with enough disk to retain it.
See [native address imports](native/addresses/README.md) for details.

## Road indexes and itinerary planning

`roadIndexes` in `regions.json` enables Rangefind's `rfroutegraph-v1` lane.
For every configured profile, the updater reuses the region PBF while it is
already local, extracts a turn-aware OSM road graph in Rust,
builds a CRP/MLD index, uploads its immutable packs, and only then publishes
its `manifest.json`. The source graph, build-only node order, route index, and
PBF are removed after a durable upload. R2 therefore retains only the files a
client can request. Each region releases its temporary files independently.

The shipped production configuration enables `car`, `bike`, and `foot`, with
an independent graph for each travel profile. Turn restrictions, one-way
roads, access tags, roundabouts, conditional/max speeds, junction delays,
road geometry, names, classes, and turn costs come from OSM and the Rangefind
profile. Internal shard count scales with PBF size up to `maxShards`, keeping
large regional graphs range-efficient without burdening small islands with
empty shards.

Each durable graph is discoverable through `routes/catalog.json`. A catalog
entry contains its region bbox and ISO metadata, profile, base URL, source
vintage, route manifest, and exact shared-OSM-node portals to neighboring
regions. Read the portal descriptor from `index.manifest.portals`. The catalog
stores it once per graph. Older catalogs can also contain a duplicate at
`index.portals`. Clients relying solely on that alias must update before
switching to a compact catalog. The catalog engine opens regional graphs
lazily and crosses borders
only where both graphs prove the same OSM node and coordinate; it never
invents a connection from bbox overlap or proximity.

Clients that do not know which capabilities a deployment provides can start
at `/.well-known/rangefind.json`. The descriptor identifies the search
manifest, route catalog, status endpoint, supported travel profiles, and each
format explicitly. The search root also embeds the same relative paths in its
`endpoints` field. Route graphs use `manifest.json` below each catalog entry's
`base`; they are not place shards and do not use `manifest.min.json`.

The route lane is incremental and resumable at region/profile boundaries:

- unchanged source + builder identities do no work;
- an interrupted upload reuses the completed local graph;
- a Rangefind route-format change rebuilds only road indexes, not search;
- regions with no connected network are recorded as unavailable and omitted
  from the catalog rather than blocking the planet run;
- a region can set `roadIndexes: false` to remain fully searchable while being
  excluded from route extraction, federation, catalog totals, and completion;
- the R2 collector reads the catalog and verifies each binary route root
  before marking old packs inside a live regional prefix for retirement.

See [native roads](native/roads/README.md) for reproducible shared-scan and
partition-cache benchmarks.

## The shard set

`regions.json` ships with the **full planet: 310 shards** (187 countries
covered, ≈78.6 GiB of PBF downloads), generated from Geofabrik's official
region index by the Rust `generate_regions` example. The policy is size-driven.
Start at country level and split regions over 2.5 GiB with available subregions —
currently the US (53 states), France (27 régions, overseas territories get
their own coverage bboxes), Germany (16 Bundesländer), Canada (13
provinces — Québec is its own shard), and Russia (10 federal districts).
Overlapping combined extracts (dach, alps, britain-and-ireland, US
macro-regions…) are excluded, double-coverage is guarded by an ISO-3166
check, and short-id collisions are parent-qualified (`us-georgia` vs the
country `georgia`).

Preview the proposed configuration from the repository root. Remove
`--dry-run` to atomically replace the configuration file. A full regeneration
replaces the region list. Use `--bboxes-only` to preserve IDs, overrides and
source paths while refreshing coverage and ISO metadata. Both operations
preserve top-level settings. Review changes before resuming an active job
because the region configuration participates in its checkpoint identity.

```sh
cargo run --manifest-path native/Cargo.toml --release --locked --example generate_regions -- --dry-run
cargo run --manifest-path native/Cargo.toml --release --locked --example generate_regions -- --bboxes-only --dry-run
```

Full regeneration checks each selected extract with a HEAD request.
`--no-verify` omits checks for leaves but still fetches sizes used for splitting.
`--index` accepts a saved Geofabrik index-v1.json. Use `--config` to operate
on a separate copy of regions.json.

## Manual runs

Run from the project root. The executable accepts the same options as the
launcher and expects credentials in the environment for publication.

```sh
# Isolated subset. Use a test provider file or run without address sources.
scripts/nightly.sh --no-upload --partial --regions monaco --work work-smoke
scripts/nightly.sh --work work-smoke --status
# Inspect an existing deployment without changing anything.
scripts/nightly.sh --check-store
# Complete scheduled publication, including R2 and Canada.
scripts/nightly.sh --max-hours 47
scripts/nightly.sh --status
# Native maintenance commands.
scripts/nightly.sh --roads-only
scripts/nightly.sh --finalize-only
scripts/refresh_root_lexicon.sh
scripts/r2_gc.sh
```

An isolated subset still uses all configured boundaries when preparing spatial
address partitions. With worldwide address sources enabled this can trigger a
full import. For small tests use a separate configuration without those
providers. `--no-upload` suppresses R2 writes but still changes local files.
Use a separate work directory for tests. `--regions` without `--partial`
requires a complete baseline for the rest of the configured shards.
`--partial` cannot upload. `--finalize-only` requires complete native shards.
The lexicon command stages updated roots under `work/root-refresh` using the
retained native vocabularies. Add `--upload` to replace matching public roots.

To tighten routing bounds on existing single-generation shards, run the
following with the normal R2 environment and launcher work directory.

```sh
work/native/osm-indexer --work work repair-coverage \
  --base https://osm.rangefind.dev/ --regions alberta,quebec
```

The default run verifies the two live roots, the retained compact manifests
and the complete zoom-15 point index. A local mirror can replace the URL.
Use `--upload` to publish the bounds with conditional writes and readback.
The command takes the launcher lock and leaves session progress intact.
Future root builds reuse the bounds only while the shard hash matches.
Shards with multiple generations keep their existing coverage.

## Scheduling (systemd)

By default the weekend timer starts Saturday at
00:15 Montreal time and gives the resumable pipeline 47 hours, stopping by
Sunday at 23:15 before the work week. There is intentionally no weekday timer;
`osm-rangefind-nightly.service` remains available only for an explicit manual
maintenance run.

The native indexer reads `acquisitionConcurrency` from the regions file (four
for production). Override it with `--download-workers 1..8` or
`INDEX_DOWNLOAD_WORKERS`. Workers fetch one PBF each and wait for the indexer
to take it before fetching another. The next ready region can start while
larger files are still downloading. On a graceful pause the downloader can
retain a partial PBF. It checks the resumed range, modification time and
complete file against the provider checksum before accepting it. Failed
validation discards the partial file and starts a fresh download.

The Linux services pass `--region-workers 2` for adaptive indexing. A manual
run defaults to one worker. Use `--region-workers 1` or `INDEX_REGION_WORKERS`
to choose the limit. Extraction, enrichment and road building can overlap
for PBFs up to 256 MiB with at most four million provider records each.
Search shard builds can overlap for compressed corpora up to 192 MiB and
two million documents each. Larger jobs run alone. A second worker requires
at least 8 GiB available memory and 8 GiB of disk headroom above the reserve
and outstanding reservations. Missing host memory metrics disable pairing.
Actual peak usage depends on region contents.

The workers share one checkpoint writer, disk budget and upload pool.
`run.activeRegions` in `work/native-v1/state.json` shows concurrent stages.
On a full refresh, the Rust builder can start search as each region finishes
acquisition and road processing. It also picks up completed regions from
the current session on restart. Search shares both worker slots and the
same memory and disk checks as acquisition. Only two additional ready
regions can wait in the queue during a run.

Early builds require the published region order and a compatible frozen
scoring baseline. The worker uploads content-addressed search packs to
their final R2 keys, checkpoints `stagedFingerprint` and prunes local packs.
In `status.json`, `index.uploadedShards` counts distinct verified uploads,
including staged packs. `stagedShards` and `canonicalUploadedShards` show
the individual checkpoints. `publishedShards` and `publicationPercent` describe
available coverage, including older generations. `refreshedShards` and
`refreshPercent` track the current refresh against the live root.
`publishedDocuments` and `lastPublishedAt` follow each verified root switch.
Garbage collection protects staged shard prefixes across pauses.
On a compatible root without global text or suggestion routing, the
worker publishes each verified single-generation region independently.
It writes a versioned manifest pair and conditionally updates the two root
objects before refreshing direct regional URLs. The final scoring check
still runs. A change of baseline rebuilds affected shards. Cross-region
routing tables wait for all shards and retain the configured order.

The production search pipeline samples up to 128 OSM and 96 civic documents
and selects 8, 16, 24 or 32 rows per compressed page. OSM places and civic
addresses can use different sizes. Repeated strings share the gzip
dictionary within each page. The map reads previews first and loads
details on selection. Full records remain the reader default. Scattered
full reads can cost more. The [benchmarks](native/search/BENCHMARKS.md)
include both access patterns. Regions with spatial capsules keep dense records.

New Rangefind 2.0 manifests (`compactSearchV4`) declare `min_rangefind_version` as `2.0.1` (while `compactSearchV3`-only manifests declare `1.3.0`). Rangefind 1.4.0 and later check this field before reading the root or a regional index and report the required upgrade. Unmarked indexes keep their previous behavior.

**Upgrade browser, mobile and native readers to Rangefind 2.0.1 before
publishing new `compactSearchV4` search data.** The checked-in configuration enables
`compactSearchV4` (Roaring `RFBM` v3 filter bitmaps and `rfdvm-v2` inline `xxh3-64`
doc-value manifests, eliminating the separate checksum sidecar RTT),
`compactSearchV3` for legacy fallback, and `autocompleteFstV2` for
the next global suggestions rebuild. Older 1.x readers cannot parse `RFBM` v3 or
`rfdvm-v2` objects. Update the library and serve matching Wasm assets.

The format switches sit outside the regional corpus identity. Completed
shards keep their checkpoints. A new generation may use the compact format
with an older base. The next full rebuild converts the base. Disabling
these settings affects future writes only. Retain the 1.3 reader until all
published compact objects have been replaced or rolled back. See the
[page formats](native/search/README.md) and [autocomplete layout](native/src/routing/README.md).

Existing staged shards can finish without reindexing. New native uploads
keep ordinal ID maps on the worker for incremental joins and mark them
with `local_id_map`. Keep these files with their checkpoints. Offline builds
still expose ID maps. The worker can read both old JSONL and compact binary
suggestion files. Geographic coverage hints let readers skip empty areas
of a region when a query has spatial bounds.

[Incremental downloads](native/PBF_DELTAS.md) are optional. Set
`PBF_DELTA_CACHE_MIB` to cap the aggregate size of retained PBF seeds.
The downloader falls back to a full transfer when reuse is poor.

Incremental search still streams both inputs and checks the ordered corpus
digest. It compares unchanged rows and quarter-degree cells inside windows
of up to 8,192 rows or roughly 8 MiB, sending only unmatched rows to the
disk-backed ID join. Moves between windows and cells still meet by ID.
Full builds and compaction still process every document. The [road cache](native/roads/README.md)
can reuse unchanged routing shortcuts on subsequent runs.

The extractor records block offsets in a bounded table while discovering
ways and administrative boundaries. Later passes revisit relevant blocks in
file order. Overflow falls back to full scans. With multiple workers and at
least 8 GiB of disk and memory headroom, one search consumer can recheck
pruned staged shards during a large region build. Missing dependencies,
dense conversions and new builds still use normal admission limits.

Before sending immutable search packs, the publisher lists the region and
skips an object only if its key, size and single-part ETag match the local
bytes. Multipart, missing and opaque tags trigger a normal upload. Canonical
metadata retains its publication order.
Before publishing, the worker checks pack inventories, decodes directory
roots and queries the staged objects using the Rangefind reader. It repairs
missing objects from retained files or rebuilds an affected search shard
from the saved corpus. Store errors stop publication. To check staged shards
without writing, run `osm-indexer --check-store --regions andorra,albania`.
The worker always lists the remote objects. For up to 24 hours it can
reuse a successful readback if the shard identity, local manifests, reader
pin, probe code and remote binary inventory including ETags match. Explicit
audits bypass this cache.
First builds, forced scoring, subsets and runs without R2 use the normal
full-corpus scoring pass. Changing worker counts or deadlines
preserves the active session.

For one full rebuild without a time limit, first let the active job stop at a
checkpoint and confirm the launcher lock is free. Install both services,
then create the request as the indexer user in the deployment directory.

```bash
sudo install -m 0644 deploy/systemd/osm-rangefind-{continuous,weekend}.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable osm-rangefind-continuous.service
mkdir -p work/native-v1
touch work/native-v1/continuous.request
sudo systemctl start --no-block osm-rangefind-continuous.service
tail -f logs/continuous.log
```

While the request exists, the weekend timer skips its run. The continuous
service resumes on reboot and retries failures after five minutes. It removes
the request on success, so subsequent boots skip it. To cancel, stop the
continuous service and remove the request. Leave the weekend timer enabled.

The host cleanup timer runs Friday at 23:00, before indexing. It takes the same
launcher lock as the indexer and skips safely if maintenance is already active,
then prunes unused Docker images, build cache, containers, networks, and named
volumes. Docker objects attached to running containers are preserved.

```bash
sudo install -m 0755 scripts/host_cleanup.sh /usr/local/sbin/osm-rangefind-host-cleanup
sudo install -m 0644 deploy/systemd/osm-rangefind-{host-cleanup,weekend}.{service,timer} /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now osm-rangefind-host-cleanup.timer osm-rangefind-weekend.timer
sudo systemctl disable --now osm-rangefind-nightly.timer 2>/dev/null || true
```

The shared lock prevents manual and scheduled maintenance from overlapping.
`nightly.sh` runs the indexer under `nice`/`ionice` and tees progress and errors
to `logs/indexing.log` by default; each service selects its own log file with
`INDEX_LOG_FILE`.

## Checkpoints, publication and disk use

- The process takes the kernel launcher lock and an exclusive PID lock.
  Use the same work directory for scheduled jobs. On a timeout or signal,
  rerun the same command. Completed jobs, regions and profiles persist in
  `work/native-v1/state.json` and provider journals. An interrupted build
  stage can be repeated. A resumed acquisition uses its address snapshot
  until it has completed all regions.
- The first native run can reuse verified schema 3 provider partitions and
  compatible global scoring statistics. It rebuilds the legacy regional
  outputs once. Each region retains a compressed corpus and a pending
  replacement until promotion. During streaming publication, once the worker
  verifies the uploaded packs, both root manifests and the versioned shard,
  it can replace the old input immediately. A hard link keeps the replacement
  readable at both names until the new state is durable. A deferred region
  retains its pending input until final publication. Keep the configuration
  and provider directories intact during upgrades.
- Global scoring stays frozen until coverage changes or the document count
  drifts past `statsDriftRatio`. Use `--force-stats` to refresh explicitly.
  [Search updates](native/search/README.md) verify the base corpus and
  compact when a generation or change threshold is exceeded. Duplicate
  geo display records are disabled by default. Set `overrides.geoCapsules`
  on a region to trade storage for fewer detail requests.
- R2 receives content first, then manifests. The uploader checks existing
  coverage, uses conditional root writes and retains the previous Canadian
  list if a refresh fails. Local pruning keeps the corpus, ID maps,
  manifests and private routing data for future deltas. `--keep-artifacts`
  retains downloaded PBFs and build outputs. `INDEX_MIN_FREE_GIB` sets a
  disk reserve for stage admission. Allow additional space for the largest
  active region, external sorting, global routing and address imports.
- `scripts/r2_gc.sh` previews retirement. The scheduled `--apply --grace-days 7`
  mode remembers first sightings across successful scans. Only managed
  immutable objects still unreachable after the grace period qualify.
  It checks object identity and publication again before deleting a batch.
  Retain `work/r2-gc-state.json`. A dry run does not advance it.

## Validation

```sh
cd native
cargo fmt --all --check
cargo clippy --workspace --all-targets --release --locked -- -D warnings
cargo test --workspace --release --locked
cargo test --release --locked --example generate_regions
# Browser UI check, using Google Chrome or STATUS_BROWSER.
cargo test --release --locked --test status -- --ignored
```

The integration suite builds flat and grouped shards, queries them through
the Rust reader, publishes a local generation update and checks that replaced
rows disappear. It also runs the healthcare encoder with an empty executable
search path and validates all seven compressed partitions. The separate
[healthcare collectors](scripts/health/README.md) use Python.

## Serving

Point a Cloudflare custom domain at the bucket. Browser clients can use
the Rangefind WebAssembly package to query the published index.

```js
import { createSearch } from "rangefind";
const engine = await createSearch({ baseUrl: "https://osm.rangefind.dev/" });
try {
  const result = await engine.osm.search({ q: "Andorra la Vella", size: 5 });
  console.log(result.results);
} finally {
  engine.close();
}
```

For routing, start at `routes/catalog.json`. Each region and profile entry
names its base path and route manifest. See the
[road graph rollout](deploy/road-index-rollout.md) for verification steps.

`deploy/cloudflare-cache-rules.json` enables a one-year edge and browser TTL
for content-addressed `.bin` and `.bin.gz` objects on `osm.rangefind.dev`,
including `rfrouteportals-v2` per-neighbor range packs. Those names include a
content hash and are immutable. Mutable HTML,
`status.json`, manifests, `.json.gz` metadata, and the root manifest remain
uncached so a newly published index becomes visible atomically. Create the
zone cache ruleset with a token that has Cache Settings Edit access:

```bash
curl --request POST \
  "https://api.cloudflare.com/client/v4/zones/$CLOUDFLARE_ZONE_ID/rulesets" \
  --header "Authorization: Bearer $CLOUDFLARE_API_TOKEN" \
  --json @deploy/cloudflare-cache-rules.json
```

### Canadian place autocomplete

A complete root publication with all 13 Canadian shards and five minutes of
budget remaining refreshes `canada/places-v1.json`. The main index can still
publish if this optional step fails. Readers fall back to normal shard search
if the compact file is unavailable. The refresh reads the compressed Canadian
corpora, then reads hospital sites directly from
[Québec's M02 facility directory](https://www.donneesquebec.ca/recherche/dataset/fichiers-cartographiques-m02-des-installations-et-etablissements).
The original OSM and Québec attributions, data dates and the Québec license
are recorded in the file. Keep both attributions visible to users.

Rows contain the ID, display name, shard, latitude, longitude, type,
population and city. The Rangefind OSM place lookup uses the last two fields
to rank localities and resolve qualified hospital names.

### Canadian healthcare directory

The [health refresh service](scripts/health/README.md) rebuilds seven typed
Rangefind partitions weekly from the Canadian OSM exports, Overture Places,
Québec M02, Ontario MOHSERLO, HealthLink BC and Statistics Canada ODHF.
It validates each release before switching the private directory and supports
an authenticated SSH pull into the TakeCare data mount.

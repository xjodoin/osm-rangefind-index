# Regional route graphs and itinerary planning

The Rust indexer writes a separate `rfroutegraph-v1` manifest for each
region and profile under `routes/<profile>/<region>/`. The public catalog
is `routes/catalog.json`. Its neighbor lists identify potential crossings.
A crossing requires matching OSM junction IDs and coordinates in both
content-addressed portal ranges.

## Build and resume

Follow the [installation instructions](../README.md#setup), then run the
dedicated lane from the repository root with the scheduled worker stopped.

```sh
INDEX_LOG_FILE=logs/road-indexing-production.log scripts/nightly.sh --roads-only --prune
```

This uses the regular process lock, disk reserve, deadlines and R2 client.
It resumes at profile boundaries and leaves place-search artifacts alone.
Use `--deadline HH:MM` or `--max-hours N` to limit wall time.
For local tests use an isolated work directory and `--no-upload --partial`.
The [road benchmarks](../native/roads/README.md#verification) compare direct,
shared and incremental builds with the same inputs.

## Verify

Use curl and jq to inspect the catalog and a representative manifest.

```sh
origin=https://osm.rangefind.dev
catalog=$(curl -fsS "$origin/routes/catalog.json")
printf '%s' "$catalog" | jq -e '
  .format == "rangefind-route-catalog-v1" and .coverage == "federated-regions"
  and .requiresAllStopsInOneRegion == false and (.indexes | length > 0)
  and all(.indexes[]; .manifest.format == "rfroutegraph-v1")'
base=$(printf '%s' "$catalog" | jq -er '.indexes[] | select(.region == "quebec" and .profile == "car") | .base')
curl -fsSI "$origin/${base}manifest.json"
```

Mutable manifests and the catalog should remain uncached. Immutable portal
packs and route packs should serve byte-range requests with HTTP 206.

The publisher refuses to drop an existing catalog entry. To pause route
updates, pass `--no-road-indexes` to a normal search run. Local pruning and
remote deletion are separate operations. The scheduled R2 collector checks
reachability, object identity and the grace period before retirement.

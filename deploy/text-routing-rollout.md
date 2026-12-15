# Federated text routing

The Rust indexer merges the retained term sets into a range-addressed
directory under `text-routing/`. It publishes immutable objects before
the root manifests. Preserve private shard build files and the native
state directory between runs.

## Build and verify

Follow the [installation instructions](../README.md#setup). A normal run
builds routing as part of finalization. If complete native shards and
their private files already exist, finalize from the repository root
with the scheduled worker stopped.

```sh
scripts/nightly.sh --finalize-only --prune
curl -fsS https://osm.rangefind.dev/manifest.min.json | jq -e '
  .text_routing.format == "rftextroute-v1" and .text_routing.term_count > 0
  and (.text_routing.shard_ids == [.shards[].id])'
```

The check requires curl and jq. Verify that an exact place-name query
opens only relevant shards. Use `--no-text-routing` to omit the routing
directory during a run. Readers can then query shards directly.

See [serving and cache rules](../README.md#serving) for edge caching of
immutable packs. Mutable root manifests must remain uncached.

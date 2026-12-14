# Native OSM search shards

The Rust library consumes newline-delimited OSM place records. It recognizes
plain text and gzip streams, including concatenated gzip members. It uses
the Rangefind Rust analysis and authority libraries pinned in Cargo.toml.
No JavaScript process is started by the builder.

- `stats` creates a frozen scoring profile and its content-addressed document
  frequency table. Keep the two together.
- `build` writes a complete shard into a new or empty directory. Set
  `scoringStats` to the scoring profile path for shared scoring across regions.
  The default spatial leaf size is 512. Set `overrides.geoLeafSize` to change
  it or `overrides.geoCapsules` to true to embed display columns in the leaves.
  The default stores results once, in the document packs.
- `update` takes the previous index, its complete corpus and the fresh corpus.
  The caller must check that the build configuration and scoring profile are
  unchanged. Fingerprints bind the base corpus to its shard. New and changed
  rows form a generation. Prior versions and mixed deletions are tombstoned.
  Deletion-only inputs, excessive deltas, exhausted generation limits and
  missing bases cause full rebuilds. Defaults for `maxGenerations`,
  `maxDeltaRatio` and `maxDeletedRatio` are 6, 0.3 and 0.005.
- Publish immutable objects and child manifests before the root manifests.
  Keep `_build/` local. For incremental builds retain it, the previous
  compressed corpus, all `manifest*.json` files and every generation's
  `docs/id-map.jsonl.gz`. Only set `remoteBase` for pruned bases with a
  verified upload to the same store and prefix. Such builds rely on remote
  immutable objects and cannot be queried from their local files alone.

External sorting spills compressed runs to the staging filesystem. Spatial
coordinates, two facet codes per row, facet dictionaries and the current
posting list use memory proportional to the shard or term cardinality.
The optional capsules pass uses scratch space for compressed display records.

## Verification

Run these commands from this directory. The first two use Rust alone. The
reader test needs the repository's npm dependencies and checks the published
reader and the garbage collector against a temporary native shard and update.

```sh
cargo test --release
cargo clippy --all-targets -- -D warnings
node tests/reader.mjs
```

For a small corpus with a matching JavaScript reference shard, the following
commands compare every posting and authority entry. Use identical input order
and scoring settings. The differential test loads both dictionaries in memory.

```sh
cargo run --release --example build -- places.jsonl.gz target/check-shard
node tests/parity.mjs path/to/reference-shard target/check-shard
```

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

## Search storage and build benchmark

The writer selects pointer widths from each shard's maximum pack number,
offset and lengths, retaining the 32-byte SHA-256 checksum. Empty facet
chunks use a dense zero mask. Populated chunks keep explicit sparse codes
for aggregation. Authority keys share prefixes at Unicode character
boundaries. Small document payloads (up to 1 KiB) use gzip level 1.
Sorts that fit in the existing 64 MiB run budget skip the disk round trip.

A local comparison on December 14, 2026 used the release build at
`2a7219e` as the baseline on macOS arm64 with Rust 1.95.0. Each cell shows
the baseline followed by the optimized writer. Times and peak resident
memory are medians of five builds per version, alternating which ran
first. Bytes include manifests and ID maps, excluding local `_build/`
files. This measures the search build from enriched records. It excludes
downloads, road graphs, global scoring and publication.

| Input | Records | Output bytes | Wall seconds | Peak MiB |
| --- | ---: | ---: | ---: | ---: |
| Andorra | 13,476 | 6,017,037 → 5,849,698 | 0.54 → 0.50 | 24.6 → 24.1 |
| Albania | 147,217 | 61,789,860 → 60,172,183 | 5.68 → 5.22 | 116.7 → 124.0 |
| Arkansas civic address sample | 100,000 | 46,264,502 → 42,973,182 | 3.10 → 2.80 | 43.2 → 41.8 |

To repeat, build the `build` example with `cargo build --locked --release
--example build` from this directory for each revision. Run each binary
with the same gzip input path and a fresh output directory, without a
scoring argument. Measure with `/usr/bin/time -lp` on macOS. The first two
inputs were complete regional corpora. The third used rows 655,781 through
755,780 inclusive, counting from one. Compressed input SHA-256 prefixes
were `6f2f630fea7e3506`, `44704dd2ad5a2c3c` and `7ae7d169dd3d4186`, respectively.
The address sample exercises exact address keys and has no free-text
postings. Its savings should not be extrapolated to a whole region.

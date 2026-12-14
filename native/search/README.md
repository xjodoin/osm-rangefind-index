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
  By default each record occupies an independent compressed member.
- Set `docPageSize` to 8 for grouped storage. One compressed RFPC page
  holds up to eight records and one checksummed RFPG pointer addresses it.
  This mode omits individual document packs. Deploy readers that support
  `docs.pages` without `docs.pointers` before publishing grouped shards.
  Compression uses one to four workers by default. Set `docPageWorkers` to
  a number from 1 through 8 to override it. At most two batches per worker
  can be in flight. Spatial capsules require individual document members,
  so enabling them selects the individual layout even with `docPageSize` set.
- `update` takes the previous index, its complete corpus and the fresh corpus.
  The caller must check that the build configuration and scoring profile are
  unchanged. Fingerprints bind the base corpus to its shard. New and changed
  rows form a generation. Prior versions and mixed deletions are tombstoned.
  Deletion-only inputs, excessive deltas, exhausted generation limits and
  missing bases or layout changes cause full rebuilds. Defaults for `maxGenerations`,
  `maxDeltaRatio` and `maxDeletedRatio` are 6, 0.3 and 0.005.
- Publish immutable objects and child manifests before the root manifests.
  Keep `_build/` local. For incremental builds retain it, the previous
  compressed corpus, all `manifest*.json` files and every generation's
  `docs/id-map.jsonl.gz`. Only set `remoteBase` for pruned bases with a
  verified upload to the same store and prefix. Such builds rely on remote
  immutable objects and cannot be queried from their local files alone.

External sorting spills compressed runs to the staging filesystem.
Numeric keys and document IDs use twelve bytes per spilled pair before
compression. Equal values sort by document ID, including both signs of zero. Spatial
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

With a compatible reader installed, run
`RF_DOC_PAGE_SIZE=8 node tests/reader.mjs` for grouped storage, search,
updates and garbage collection checks. The `build` and `update` examples
read this environment variable for testing. Library callers use
`config.docPageSize` directly.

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

## Grouped storage measurements

Local macOS release builds, ordered enriched JSONL inputs, five runs per
variant alternating build order. The baseline was `71e379b`. Sizes include
both manifests and the ID map and exclude the private `_build` directory.
RSS is the median process peak. These timings exclude download, upload,
global scoring and verification.

| Input | Documents | Old → new bytes | Median seconds | Peak RSS, MiB |
| --- | ---: | ---: | ---: | ---: |
| Andorra | 13,476 | 5,849,698 → 3,277,700 | 0.51 → 0.43 | 27 → 31 |
| Albania | 147,217 | 60,172,183 → 32,154,325 | 5.54 → 4.44 | 116 → 117 |
| Arkansas civic sample | 100,000 | 42,973,182 → 13,823,080 | 2.96 → 2.23 | 40 → 49 |

To repeat the build comparison, compile the example on the baseline
revision and again on the new revision. Use a fresh directory for each run.

```sh
cargo build --release --locked --example build
/usr/bin/time -lp ../target/release/examples/build corpus.jsonl.gz baseline
RF_DOC_PAGE_SIZE=8 /usr/bin/time -lp ../target/release/examples/build corpus.jsonl.gz grouped
```

On these inputs every hydrated record matched. A ten-result search for
Escaldes read 100,060 bytes versus 168,151 previously. Tirana read 138,411
versus 235,791. These are cold local reader bytes after opening the manifest.
Ten evenly spaced document lookups in Andorra read 7,390 bytes versus
2,616 because each lookup decodes up to eight rows. Ten consecutive lookups
read 1,203 bytes versus 2,369. Workload distribution affects transfer costs.

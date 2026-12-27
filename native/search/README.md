# Native OSM search shards

The Rust library consumes newline-delimited OSM place records. It recognizes
plain text and gzip streams, including concatenated gzip members. It uses
the Rangefind Rust analysis and authority libraries pinned in Cargo.toml.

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

Run these commands from this directory. The integration test opens both
flat and mixed-page shards with the pinned Rust reader. It checks
autocomplete, addresses, facets, geographic ordering, preview and full
hydration, and the results of a generation update.

```sh
cargo test --release --locked
cargo clippy --all-targets --locked -- -D warnings
cargo test --release --locked -p osm-indexer --test reader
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

## Experimental lossless address pages

Set `addressPagesV2: true` with grouped documents to opt into
`docs.pages.encoding = "rfdocpagecols-v2"`. The example builder accepts
`RF_V2=addressPagesV2`. Deploy a compatible native and WebAssembly reader
before publishing these pages. Older readers reject the new encoding.
Unmarked pages, sparse extra records and embedded spatial capsules retain
the previous encoding. A rollback rebuilds any incompatible generation.

RFPC version 2 keeps the column order and adds four one-byte tags.

| Tag | Exact representation |
| --- | --- |
| 8 | Copy the row title to its name or address. |
| 9 | Form an OSM URL from the literal `https://www.openstreetmap.org/` and the document ID. |
| 10 | Reconstruct the title or address from the house number and street, optionally prefixed with `unit-`, then append each present city, state, postcode and country separated by a comma and a space. |
| 11 | Reuse the preceding row's string in the same column for street, suburb, city, district, state, postcode, country, source, category or type. Limited to 4,096 UTF-8 bytes. |

The writer checks the original string byte for byte before substituting a
tag. Unusual punctuation, leading zeroes, alternative labels and URL
exceptions survive unchanged. Each page is independently readable. The
reader reconstructs forward references after decoding their source fields
while preserving the original object key order.

## Mixed pages and lossless numeric deltas

Enable `adaptiveDocPages` and `mixedDocPages` with `docPageSize=8` and
set `osmDocs` to the number of OSM rows before the imported addresses.
An OSM prefix uses up to 16 rows per page. The writer probes up to 96
civic rows separately. It picks the largest of 32, 24 or 16 rows whose
sampled compressed mean is at most 1,792 bytes and peak at most 2,304
bytes, falling back to 8. Tails shorter than 32 rows fit in one page.
These are sampling thresholds, not hard limits on subsequent pages.
Optional details and geometry use sparse, independent 32-row pages.

Deploy updated JS and Rust readers before enabling `numericDocDeltas`.
Readers at `524ee46` support the page sizes but cannot decode numeric
deltas. This option only affects mixed primary pages. A generation
declares the extension with `docs.pages.numeric_deltas="zigzag-i32-e7-v1"`.
Each RFPC column starts with a zero predictor. Tag 7 contains a zigzag
signed 32-bit change as an unsigned LEB128 integer. Add the change to
the predictor using checked signed 32-bit arithmetic. Divide the result
by 10,000,000 for `lat` and `lon` and use it directly for other fields.
The writer requires identical decoded f64 bits. Otherwise it emits the
existing f64 tag, including for signed zero and overflow. Only tag 7
updates the predictor. A generation update can retain unmarked older
pages. Disabling deltas forces a full rebuild if any generation uses them.

Build a mixed-page shard from this directory.

```sh
export RF_DOC_PAGE_SIZE=8 RF_ADAPTIVE_DOC_PAGES=true RF_MIXED_DOC_PAGES=true
export RF_NUMERIC_DOC_DELTAS=true
RF_OSM_DOCS=0 cargo run --release --locked --example build -- addresses.gz output
cargo test --release --locked -p osm-indexer --test reader
```

### Local measurements

The baseline was the mixed writer at `d13fde7`. Both builds used the same
ordered input, with all rows counted as OSM for Andorra and Albania and
zero for the Arkansas civic sample. Build seconds are medians of three
alternating release runs on macOS. Shard bytes exclude `_build`. Preview
bytes are the mean response body bytes for 100 cold JS reader calls
with 20 uniformly sampled row IDs, including pointer reads and excluding
manifest loading. All hydrated records matched the baseline.

| Sample | Shard bytes | Build seconds | Sparse preview bytes | p95 primary member bytes |
| --- | ---: | ---: | ---: | ---: |
| Andorra, 13,476 | 2,982,747 → 2,856,102 | 0.41 → 0.40 | 45,617 → 44,312 | 1,102 → 952 |
| Albania, 147,217 | 29,068,417 → 27,832,514 | 4.30 → 4.31 | 25,020 → 23,106 | 1,069 → 935 |
| Arkansas, 100,000 | 9,702,365 → 8,888,716 | 2.06 → 2.03 | 47,812 → 43,135 | 2,026 → 1,772 |

The ordered civic sample kept 32 rows. Shuffling the same records with
Python's `random.Random(11).shuffle` selected 24, reducing p95 member
size from 2,443 to 1,774 bytes. Mean sparse reads dropped from 62,558 to
47,610 bytes but requests increased from 31.68 to 33.08 per call.
This stress case deliberately removes address locality.

### Immutable object reuse

A separate test used the original mixed format and frozen Albania scoring
statistics. Appending “ Central” to the name and search name of one venue
(row 73,634) left 19 of 37 rebuilt immutable files unchanged by relative
key and SHA-256. They accounted for 12,705,297 of 28,609,614 bytes. A
generation retained all 37 previous files and added 23 files totaling
6,897 bytes. This compares local `.bin` and `.bin.gz` inventories only.
Use `RF_SCORING_STATS=stats/scoring-stats.json` with the build example
to reuse a profile when rebuilding a modified corpus.

Simulating content-based splits of the 7,188,523-byte rebuilt primary
pack at 256 KiB, 1 MiB and 4 MiB targets gave 22, 7 and 2 objects with
224,395, 969,606 and 4,916,236 changed bytes respectively. Cuts were
permitted after half a target at member hashes divisible by the target
in bytes divided by 780, and forced at twice the target. This excludes
pointer table changes. Generation reuse was cheaper for this edit, so
the writer keeps the existing pack boundaries.

### Sparse place filters

A full build can publish three independent gzip files under
`geo.fields.location`. Each file lists only points with at least one of its
three tags. The reader loads just the requested groups and intersects them
by point before fetching geo pages. Distance and ranking still use the geo
tree. Each group can fall back to the ordinary columns independently.

| Key | Format | Magic | Facets in mask order |
| --- | --- | --- | --- |
| access | rf-access-v1 | RFAX | wheelchair, toilets_wheelchair, payment_contactless |
| service | rf-service-v1 | RFSV | delivery, takeaway, drive_through |
| amenity | rf-amenity-v1 | RFAM | internet_access, outdoor_seating, reservation |

All integers are little-endian. The header holds the four magic bytes,
followed by four 32-bit words for version 1, total geo points, leaf size and
row count. Each 12-byte row holds a 32-bit zero-based position in the final
geo tree, three 16-bit masks and a 16-bit scalar type code. Bit zero
represents facet code one. Zero masks and type code zero indicate missing
values. Positions are strictly increasing. Divide by the leaf size for the
leaf index and take the remainder for the ordinal within that leaf.

The builder omits a group when any of its posting lists is incomplete,
a type is multivalued or too large, no rows qualify, or more than 262,144
documents carry the indexed tags in that group. Readers verify the geo root
reference, compressed SHA-256, size and row structure before using it.
Older readers ignore the optional files. Pass `geoAccessIndex: false` to
the reader to compare the paths on one shard.

## Comparing search layouts

The following booleans belong to the JSON passed to `rf_search::build`.
They are off by default. They require compatible readers before publication.
Build fresh shards for a comparison. Enabling an option does not re-encode a
reused generation.

| Option | Change | Reader requirement |
| --- | --- | --- |
| `adaptivePostings` | Choose gap, run, dense or bit-packed encodings while preserving document order and the original dictionary boundaries | RFPS v6 decoder |
| `streetPagesV3` | Encode civic rows by street and locality, falling back to v2 where needed | RFPC v3 decoder |
| `contentDefinedPacks` | Use member checksums to choose stable pack boundaries | Existing pack tables |
| `addressPagesV2` | Encode repeated address components in grouped primary pages | RFPC address decoder |
| `adaptiveBitmapsV2` | Choose sparse byte masks when their compressed size beats the dense bitmap | Adaptive filter decoder |
| `zstdPagesV2` | Choose gzip or dictionary Zstandard per primary page by compressed size | `zstd-pages` |
| `spatialPagesV2` | Reorder within 96-row windows and map logical IDs to physical rows | `spatial-pages` |

The 8 KiB dictionary in `src/rfpc-v2.dict` comes from the synthetic data in
`examples/train_dictionary.rs`. Keep its SHA-256 identical to the Rangefind
reader copy. Changing it requires a new dictionary ID. The global suggestions
option is separate and documented in [routing](../src/routing/README.md).

Run from the native workspace. Use an absolute path to a gzip JSONL corpus
with OSM records first, followed by address records. Set `RF_OSM_DOCS` to
the actual OSM count. The output directories must be empty or absent.

```sh
export RF_DOC_PAGE_SIZE=8 RF_ADAPTIVE_DOC_PAGES=true
export RF_MIXED_DOC_PAGES=true RF_NUMERIC_DOC_DELTAS=true
: "${RF_OSM_DOCS:?}" "${CORPUS:?}" "${OUT:?}"
cargo build --release --locked -p rf-search --example build
flags=streetPagesV3,adaptiveBitmapsV2,adaptivePostings,contentDefinedPacks
RF_V2='' target/release/examples/build "$CORPUS" "$OUT/base"
RF_V2="$flags,zstdPagesV2" target/release/examples/build "$CORPUS" "$OUT/lean"
RF_V2="$flags" target/release/examples/build "$CORPUS" "$OUT/simple"
RF_V2="$flags,zstdPagesV2,spatialPagesV2" target/release/examples/build "$CORPUS" "$OUT/spatial"
```

Use the matching Rangefind checkout's `scripts/format-bench` to compare
the resulting directories. The native workspace pins Rangefind `2.0.1` from
crates.io. Run `cargo test --release --locked --test reader --test spatial` to
check legacy, compact 1.3, Rangefind 2.0 (`RFBM` v3 Roaring bitmaps +
`rfdvm-v2` inline `xxh3-64` doc-value manifests), mixed-generation, and spatial
hydration. The scheduled pipeline calls `enable_rangefind_v2_search` for new
writes when `compactSearchV4` is true (falling back to `enable_compact_search`
when only `compactSearchV3` is true) and preserves explicit per-region
settings. Spatial reordering stays off by default.

## Content-defined packs

Set `contentDefinedPacks` on the shard build, or use
`RF_V2=contentDefinedPacks` with the build example. The default remains
off. This option works with the existing reader. It changes pack boundaries
for term and authority directories, external postings, document payloads and
document value packs. Geographic point packs stay contiguous to preserve
range coalescing.

Each compressed member contributes its existing SHA-256 checksum as a
boundary candidate. Larger members get greater weight. The first 16 packs in each stream
use a 2 MiB cap. Subsequent packs use a 16 MiB cap to limit object counts
in large shards. A single larger member stays intact. The builder prefers
cuts after half the cap.
Pack ordinals remain in the reader tables. A fixed numeric filename prefix
lets an unchanged pack keep the same key after an earlier split.

Use a complete gzip JSONL file with the OSM rows first. Set `RF_EDIT_CORPUS`
to that file and `RF_OSM_DOCS` to its OSM row count. From the native
workspace, compare two full rebuilds of the same shard.

```sh
cargo test --release --locked -p rf-search --test pack_reuse -- --ignored --nocapture
```

The benchmark changes a single indexed search name and totals the files
whose keys change, plus the two public manifests. A first migration will
replace most packs. Savings apply to subsequent full rebuilds under the
same prefix. New generation paths still have their own keys. This can
increase object count, so also compare reader requests and file counts.

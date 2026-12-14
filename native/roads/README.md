# Native road graphs

`rf_roads::build` reads a local PBF twice and writes one complete
`rfroutegraph-v1` index to the specified staging directory. Supply one
profile (`car`, `bike`, or `foot`) and the region's `roadIndexes` options.
The caller supplies `portalRegions` as a list of objects with `id` and
`bbox` in south, west, north, east order. A west longitude greater than
the east longitude represents antimeridian coverage.

For multiple profiles, create one `rf_roads::Source` per region. Pass
the PBF, an existing private scratch directory and the number of profiles
still requiring a build. The first call to `source.build` filters ways and
relations, then reads only the relevant node blocks. All profiles replay
the same compressed records from an anonymous temporary file. Each build
returns its own manifest, so the caller can checkpoint and publish that
profile immediately. Only one graph is in memory at a time. Dropping the
source releases the shared input file. A single pending profile reads
the PBF directly.

The caller owns promotion and disposal of the staging directory.
`NoNetwork` means a valid extract has fewer than two mutually reachable
nodes for the selected mode. Treat any other error as a failed build.

## Reuse between builds

Call `Source::new(...)?.with_partition_cache()` to retain routing shortcuts
between builds in a private, per-region scratch directory. Use an exclusive
writer for that directory. Each profile has a single checksummed cache of
up to one eighth of the PBF size, bounded between a 128 KiB allowance and
an 8 MiB maximum. The three persistent files together occupy at most
24 MiB. Reserve another 8 MiB for the temporary file during replacement.
A missing, obsolete or damaged cache triggers normal recomputation.

The builder always refreshes topology, connected components, cell borders,
cross-cell arcs, portal candidates and the published packs. Only a cell's
shortest-path calculation is reusable. Its key covers the ordered local
arcs, boundary nodes, weights for the current time bucket, toll and
access flags, and physical limits. Reused paths get current global node
and restriction IDs. Parent cells receive the new child paths before
checking their own keys. Changed connectivity can therefore invalidate
shortcuts all the way up the hierarchy. The `partition_stats()` method
reports reused and rebuilt contractions and retained bytes per build.

## Verification

Run the Rust tests and build the example directly in this directory.

```sh
cargo test --release
cargo clippy --release --all-targets -- -D warnings
cargo build --release --example build_roads
../target/release/examples/build_roads monaco.osm.pbf out/car car
```

To measure shared preparation against direct scans, run both modes in
separate output directories on the same local PBF. Each command builds
all three profiles sequentially in one process. The output trees should
be identical.

```sh
time ../target/release/examples/build_roads region.osm.pbf direct all-direct
time ../target/release/examples/build_roads region.osm.pbf shared all
diff -qr direct shared
```

To verify an incremental update, choose two extracts of the same region
and use a private cache outside the output trees. The example prints the
cache counters on stderr. Compare the updated tree with a clean build.

```sh
ROAD_CACHE_DIR=private ../target/release/examples/build_roads old.osm.pbf seed all
ROAD_CACHE_DIR=private ../target/release/examples/build_roads new.osm.pbf update all
../target/release/examples/build_roads new.osm.pbf clean all
diff -qr clean update
```

The optional compatibility tests use a separate Rangefind installation
as an independent reader. Set `RF_READER` to its absolute checkout path
or install the repository's development dependencies. These checks are
separate from the production runtime.

```sh
node tests/reader.mjs monaco.osm.pbf
```

The Monaco check covers all modes, two shards, time buckets, checksums,
geometry, overlays, portals and deterministic builds.

For differential testing, use a Rangefind checkout that contains the
reference benchmark. Set `RF_READER` to that checkout and choose a fresh
output directory for the baseline.

```sh
node --expose-gc "$RF_READER/scripts/benchmark_native_indexer.mjs" monaco.osm.pbf baseline car
PROFILES=car DIFF=1 node tests/compare.mjs baseline out 16
```

The differential test expects a reference tree containing `car.graph.bin` and `car/` from
the earlier builder and a candidate tree containing `car/` from Rust.
Omit `PROFILES` to compare all three modes. The test reports differences
in route results and exits nonzero for review. For example, the earlier
builder could shift lane signs and vehicle limits onto the wrong edges
when splitting a centre turn lane. The Rust builder carries those fields
with the source segment.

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
source releases the scratch space. A single pending profile uses the
direct path without creating a temporary file.

The caller owns promotion and disposal of the staging directory.
`NoNetwork` means a valid extract has fewer than two mutually reachable
nodes for the selected mode. Treat any other error as a failed build.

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

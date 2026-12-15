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
cross-cell arcs, portal candidates and the published packs. Each cell's
shortcut cache key covers the ordered local
arcs, boundary nodes, weights for the current time bucket, toll and
access flags, and physical limits. Reused paths get current global node
and restriction IDs. Parent cells receive the new child paths before
checking their own keys. Changed connectivity can therefore invalidate
shortcuts all the way up the hierarchy. Dense shortcut matrices store
differences in distance to each target across rows. Earlier cache entries
with absolute distances remain readable.

Spare cache space holds compressed leaf and geometry members. The builder
checks the compressor version and target and compares decompressed bytes
against freshly encoded content. Shortcut entries take priority. The
`partition_stats()` method reports reused and rebuilt contractions,
`gzip_reused` members and retained bytes per build.

Spatial partitions prefer a fixed grid line near the median while respecting
leaf capacity. Pack boundaries reset every 32 leaves at the default 2 MiB
target, with earlier splits for oversized groups. Both choices reduce churn
after local edits. The first build can replace many packs. Edits near capacity
thresholds and shifts in global node IDs can still affect other leaves.
Graph fingerprints cover the encoded leaves and geometry. The wire format
remains `rfroutegraph-v1`.

### Controlled update benchmark

On the Luxembourg extract (SHA-256
`eb3c9b35fcfeda405b87890dbadfc307aec4bf06166968afed0b4680e578c0ac`),
add one residential way through nodes 25725141, 99999999999 and 1194520107.
The middle node is new at 49.6163845, 6.2567521. Car graph nodes increase
from 132,298 to 132,302. Five alternating release runs on macOS with
`RAYON_NUM_THREADS=2` each seeded a fresh cache before timing the edit.
Times are medians for the full example process, including PBF reads.

| Car update | Prior builder | Spatial cuts and reuse |
|---|---:|---:|
| CPU seconds | 1.486 | 1.308 |
| Elapsed seconds | 0.956 | 0.796 |
| Reused contractions out of 146 | 42 | 145 |
| Private cache bytes | 577,616 | 4,029,274 |
| Graph bytes | 4,548,265 | 4,514,273 |
| Object and top packs | 4 | 9 |
| Reused pack bytes | 0 | 1,156,018 |
| Changed pack bytes | 4,485,418 | 3,295,256 |

Pack counts compare content-addressed filenames before and after the edit
within each builder version. They estimate potential upload savings and
exclude manifests, root, names and portals. All three cached profiles
matched clean builds byte for byte. Results depend on where the edit falls.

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

The Rust suite covers shared and direct scans, topology, turn restrictions,
portals and partition reuse. The workspace garbage-collection tests build
a regional graph and verify reachability of native packs and portal ranges.

# Incremental Geofabrik downloads

Set `PBF_DELTA_CACHE_MIB` to a positive integer for an aggregate disk budget
in MiB. The default is zero. Each configured region receives an equal share
up to 64 MiB. Files smaller than 256 KiB or larger than their share use the
ordinary downloader. For example, a 1,024 MiB budget and 128 configured
regions allow one seed per region up to 8 MiB. Subset runs use the same
denominator as the full configuration.

Each downloaded PBF can leave a hard link under
`native-v1/pbf-seeds/<region>.seed` on the same filesystem. Removing the
normal staging file leaves only this one generation. The next invocation
removes obsolete and oversized seeds or clears them when disabled. The
worker skips new seeds with less than 1 GiB of headroom above the disk
reserve and clears seeds at startup under pressure. Download reservations
can reclaim seeds before retrying the space check.

Completed checkpoints and interrupted transfers keep priority. Local inputs
are excluded. For changed remote files, Rust samples 32 bytes every 64 KiB
using multipart HTTP ranges. It checks both endpoints of potential matches
near the same position in the previous extract. It always downloads the
header chunk and tail. Below 5% reuse in the first sample batch or overall,
it switches to a regular GET. Repacking can invalidate most compressed
bytes even after a small map edit. Extra requests can increase elapsed time.

The complete reconstructed file must match Geofabrik's published MD5 and
size before atomic installation. Every response must match the HEAD
identity and requested ranges. Missing history, changed validators, invalid
ranges and checksum failures discard the attempt and use the ordinary
downloader. The old extract is never accepted as current from probes alone.
No replication sequence or change history is required.

Run the local tests from `native/` with
`cargo test --release --locked -p osm-indexer pipeline::replication`.
An optional live benchmark compares a dated Geofabrik transfer against
independent local fixtures and the ordinary Rust downloader.

```sh
PBF_URL=https://download.geofabrik.de/europe/monaco/monaco-261213.osm.pbf \
PBF_SEED=/path/to/monaco-261212.osm.pbf \
PBF_EXPECTED=/path/to/monaco-261213.osm.pbf \
cargo test --release --locked -p osm-indexer live_delta -- --ignored --nocapture
```

Choose available dated files. Set `PBF_EXPECT_MISS=1` for a heavily repacked
fixture to verify early rejection. Reported transfer bytes include multipart
framing and probes, excluding HTTP headers and the MD5 sidecar.

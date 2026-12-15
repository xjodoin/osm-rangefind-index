# Native address imports

The indexer calls `prepare_with_control` once with the configured providers and
all region boundaries. It calls `enrich_with_control` for each region requiring a
fresh corpus. The importer decompresses inputs in process.

- Providers can be local files, HTTP(S) files or OpenAddresses batch jobs.
  Use `path` for a local file. CSV, TSV and JSONL support plain, gzip and ZIP
  input. The existing `address-sources.example.json` shows the GeoNames fields,
  attribution and OpenAddresses token variable.
- Spatial routing handles overlapping regions and antimeridian crossings.
  Prefer matching ISO country and subdivision codes where available.
- OpenAddresses workers stream separate gzip fragments. Before appending a job,
  the coordinator records the old lengths in a schema 3 journal. Interrupted
  appends rewind to those offsets before retry. Completed jobs keep their
  catalog snapshot across the provider's refresh interval. Keep the complete
  region list and the original `work/address-sources` directory when resuming.
- Enrichment uses an exact, local SQLite index. The Bloom filter avoids
  unnecessary reads. Every potential match still goes through the exact
  lookup. The candidate cache can outlive changes to the OSM base. Set
  `ADDRESS_CANDIDATE_CACHE=0` to save disk space at the cost of rebuilding
  candidates. The SQLite scratch directory is reclaimed at restart.
- Set `reuseCached` on the sources configuration to reuse downloaded files and
  the prior catalog during a resumed run. New or missing jobs still need a
  valid token. An interrupt or deadline stops processing without committing
  incomplete output.

## Checks and comparison

Run from `native/addresses`. The Rust tests use local fixtures and a loopback
HTTP server. The comparison example accepts a fixture directory containing
`address-sources.json`, `regions.json` and `osm.jsonl.gz`. It prints counts
and timings for partitioning and enrichment.

```sh
cargo test --release --locked
cargo clippy --all-targets --locked -- -D warnings
cargo run --release --locked --example compare -- /path/to/fixture /path/to/isolated-work
```

## Preflight for existing partitions

`cargo run --release --example inspect_cache < inventory.json` verifies a
metadata-only inventory without touching provider endpoints or partition
data. Include the original `regions` and `sources` arrays, preserving order,
and a `providers` object keyed by source id. Each provider needs these fields.

- `meta` containing the source identity and local byte count from
  `source.meta.json`. For OpenAddresses append the entries in catalog order,
  selecting only `source`, `layer`, `name`, `job`, `updated` and `size`. Keep
  missing keys absent and explicit nulls intact.
- `partition` containing `partitions.meta.json` or the in-progress
  `partitions.progress.json`.
- `present` listing region ids with an existing nonempty partition file.
- `downloadBytes` for file providers containing the actual cached archive size.

Keep credentials and temporary download links out of this inventory. A
successful check verifies the checkpoint identity and the supplied inventory.
It does not decompress the partitions or verify every record. A successful
partial result means that the job can resume at its recorded checkpoint.

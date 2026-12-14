# Native address imports

The indexer calls `prepare_with_control` once with the configured providers and
all region boundaries. It calls `enrich_with_control` for each region requiring a
fresh corpus. Neither path uses a subprocess, Node or an external decompressor.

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
HTTP server. The optional JS oracle uses the reference package from the
indexer's `npm ci` installation. Its input decoder preserves UTF-8 characters
that span compression chunks. The real-data test reads the local
[GeoNames Canadian postal code archive](https://download.geonames.org/export/zip/CA_full.csv.zip)
and requires `unzip` only on the reference side.

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release --example compare
node tests/compare.mjs
node tests/compare.mjs /path/to/CA_full.csv.zip
```

The test compares every regional partition count and the SHA-256 digest of
the decompressed Québec corpus, on both cold and candidate-cache passes.
Times exclude network transfer, process startup and verification. Enrichment
includes writing a gzip corpus. A paired run on macOS arm64 with Node 24.10.0
used 900,676 GeoNames records from December 14, 2026, routed across 13 Canadian
regions, and 226,644 Québec postal documents plus one base record.

| Measure | JS | Rust |
| --- | ---: | ---: |
| Canada partitioning | 2,614 ms | 1,298 ms |
| Québec cold enrichment | 8,616 ms | 1,982 ms |
| Québec replay | 586 ms | 204 ms |
| Canada partition bytes | 171,455,150 | 8,173,022 |
| Québec output bytes | 7,553,340 | 7,153,916 |

The synthetic 200,000-row fixture also matched all 171,072 output documents.
These comparisons cover address processing only. They exclude PBF extraction,
search and road indexing, uploads and cleanup.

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

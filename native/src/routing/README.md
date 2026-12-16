# Global autocomplete dictionary

Set `autocompleteFstV2` to `true` at the top level of the indexer configuration
to opt into compact suggestion segments. The checked-in configuration enables this. Omitting the flag leaves existing artifacts
and their cache key unchanged. Upgrade both the native and WebAssembly readers
before enabling this encoding. To roll back, disable the option and rebuild
the global routing artifacts. Regional shards do not change.

The global directory still locates segments by the first ten UTF-16 units
of the suggestion key, rounding up at a surrogate pair. Each RFLP version 2
segment describes at most 512 prefixes with a deterministic acyclic prefix
transducer. Each terminal emits the current RFAU page number or advances by
one. A prefix subtree selects a contiguous interval of pages. Multiple small
adjacent prefixes share one compressed RFAU member and one SHA-256 checksum.
The writer closes a page at a prefix boundary after reaching 32 rows or
2 KiB of uncompressed records, whichever occurs first. Individual prefixes
are never divided. Each page retains the maximum rank across all its rows
as a safe upper bound. The reader filters its rows by the full normalized
input and preserves existing ranking, counts, ordinal ties and document hints.

The regression test in `prefix.rs` compares cold and repeated suggestions on
both layouts, including segment boundaries, wide prefixes, non-BMP text,
duplicate ranks and misses. A larger replay accepts the following local files.

- `$FST_REPLAY/queries` contains one prefix per line.
- `$FST_REPLAY/<region>/_build/suggest.rfsg.gz` contains the private regional
  sidecar. The older `suggest.jsonl.gz` works too. Region directories are
  sorted lexicographically, so zero-pad numbered directories.

Run from the native workspace with a reader that understands RFLP version 2.

```sh
cargo test --locked --release --bin osm-indexer prefix_transducer_preserves
# Optional replay with FST_REPLAY set
cargo test --locked --release --bin osm-indexer prefix_transducer_replay -- --ignored --nocapture
```

Each query alternates which arm runs first. Cold timings use a fresh engine
after opening the manifest. Warm timings repeat the same query immediately.
Reported read counts and bytes include both calls on the local file transport.
The comparison excludes diagnostic stats and checks exactness separately.

## December 16, 2026 sample

The comparison used the complete gzip members within the first 256 KiB of
six public suggestion packs (0, 20, 46, 80, 100 and 107). Both layouts were
rebuilt from the same 56,679 published keys, reconstructing sidecars from
the visible ordinal rows, counts and top document hints. This is a sample
of the global dictionary, so it cannot predict whole-index savings. The two
outputs occupied **2,120,967 and 966,582 bytes** including both test manifests.

For 1,000 distinct prefixes sampled from normalized keys, all eight-result
requests returned identical suggestions across formats on each engine.
Native used one cold and one warm call per format. Chromium used two
alternating rounds with one cold and two warm calls per format. Warm calls
reused the engine. Native ran on local files and Chromium used loopback HTTP.

| Engine and cache | Legacy p50 / p95 / p99 (ms) | Compact p50 / p95 / p99 (ms) |
| --- | --- | --- |
| Native cold | 0.491 / 2.763 / 3.501 | 0.316 / 2.536 / 3.080 |
| Native warm | 0.010 / 0.107 / 0.692 | 0.010 / 0.097 / 0.397 |
| Chromium cold | 2.3 / 5.3 / 7.9 | 2.1 / 5.0 / 6.5 |
| Chromium warm | <0.1 / 0.2 / 0.7 | <0.1 / 0.2 / 0.5 |

Native query reads fell from 41,078,027 to 16,882,523 bytes. Chromium cold
reads over two rounds including manifest loading fell from 85,299,810 to
36,952,970 bytes. The timings exclude manifest loading and can vary with
host load. Hydration and geographic reranking are outside this measurement.

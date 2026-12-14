# Adaptive search checks

Measured on macOS with release binaries. Compare the previous indexer
(`f306576`, fixed 8) and adaptive builds on identical gzipped inputs.
Count all shard files except private `_build` files, including ID maps.
These are sample sizes. No extrapolation to the entire catalogue is implied.

| Input | Records | Rows/page | Previous bytes | Adaptive bytes | 20 scattered hits, mean bytes before → after |
|---|---:|---:|---:|---:|---:|
| Andorra | 13,476 | 16 | 3,277,700 | 2,998,400 | 41,987 → 54,029 |
| Albania | 147,217 | 16 | 32,154,325 | 29,277,731 | 20,384 → 34,625 |
| Arkansas civic sample | 100,000 | 32 | 11,030,776 | 7,187,505 | 19,286 → 43,621 |

The JavaScript reader at Rangefind `0b62a8c` hydrated all IDs and aliases.
The transfer test used 100 cold batches per input with pointer reads and
merged ranges included. Contiguous 20-row reads took two requests and
increased from 2,920 to 3,252 bytes, 2,604 to 2,851 bytes, and 1,993 to
2,274 bytes respectively. Full build CPU time was similar on Albania.
Concurrent compilation affected elapsed time.

Run from the native workspace with a gzipped regional corpus and empty
output paths. The examples accept environment flags independently of
production configuration.

```sh
cargo build --locked --release -p rf-search --examples
export RF_DOC_PAGE_SIZE=8
target/release/examples/build "$input" fixed stats
RF_ADAPTIVE_DOC_PAGES=true target/release/examples/build "$input" adaptive stats-new
target/release/examples/update fixed "$input" "$fresh" next stats/scoring-stats.json
```

To isolate the delta algorithm, use the same previous shard and scoring
file on both revisions with fixed eight-row pages. Append " Updated" to
the name of each record in [41.31, 41.32) latitude and [19.81, 19.82)
longitude in Albania, preserving other lines byte for byte. This changed
998 rows. Three alternating runs gave median 1.26 → 0.79 s and median
peak RSS 44.7 → 25.0 MB. Generation entries and pack bytes matched.
Both inputs still require decompression and hashing. Large changes can
still trigger a full build.

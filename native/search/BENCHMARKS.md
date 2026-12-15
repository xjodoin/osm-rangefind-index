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

## Mixed pages and previews

Compared with `7dbf98f`, using Rangefind `524ee46`. Each entry is the
mean bytes for 20 scattered hits over 100 cold batches including pointers.
Full hydration preserved all 260,693 IDs across these three inputs.

| Input | Previous full | New preview | New full |
|---|---:|---:|---:|
| Andorra | 54,029 | 45,617 | 81,294 |
| Albania | 34,625 | 25,020 | 49,936 |

For contiguous hits the same three measurements were 3,252 / 1,742 / 4,239
and 2,851 / 1,750 / 4,101 bytes. The standalone Arkansas civic sample
changed from 47,816 to 47,812 bytes for scattered previews. These are
payloads, not latency measurements. The map benefits when a user opens
only a few results. Fetching every detail can require more bytes.

Concatenating the Andorra and Arkansas inputs gave 113,476 rows. Set
`RF_ADAPTIVE_DOC_PAGES=true` for both builds and add
`RF_MIXED_DOC_PAGES=true RF_OSM_DOCS=13476` for the second build.
The page sizes changed from 16 to 16/32. Shard bytes including the local
map fell from 13,850,900 to 12,698,014. Median wall time over three pairs
went from 2.46 to 2.54 seconds. Scattered civic reads in the combined shard
rose from 31,578 to 45,461 bytes. Separate compressed field dictionaries
increased size in the samples, so the writer retains per-page compression.
The `field_dict_probe` example measures that alternative.

The two place inputs had 160,827 private suggestion rows. Gzipped binary
storage used 256,449 and 2,489,471 bytes, down from 298,368 and 2,938,808
for JSONL, with identical decoded rows. Retaining the three ordinal ID
maps locally avoids 1,517,712 bytes of new uploads across the samples.
Existing objects are unaffected.

## Selective extraction and repeated queries

Against `d13fde7`, local release extraction on the same input yielded
byte-identical gzip outputs. Timings exclude one warm-up per executable
and use the median of alternating paired runs.

| Input | Documents | Pairs | Previous seconds | Selective seconds |
| --- | ---: | ---: | ---: | ---: |
| Monaco | 4,361 | 5 | 0.092 | 0.082 |
| Andorra | 13,469 | 7 | 0.334 | 0.284 |
| Luxembourg | 344,414 | 3 | 6.251 | 5.298 |

The extraction and search trials used different snapshots. See the
[writer measurements](README.md) for numeric encoding, civic page sizes
and incremental upload comparisons.

Compare the original `524ee46` reader and mixed pages with `4440ead`
and numeric pages. Six 20-hit searches per region returned identical
ordered IDs. Each trial opened a fresh JS engine with a preloaded
manifest, single-range requests and cached files in memory. Rotating
the mode order, repeat each query 40 times after two warm-ups.
For simulated latency, add 20 ms to each fetch and use four measured
repetitions after two warm-ups. Concurrent fetches can overlap.

| Preview | Mean bytes | Mean reads | Local median ms | Simulated median ms |
| --- | ---: | ---: | ---: | ---: |
| Andorra | 145,227 → 138,897 | 27.50 → 27.17 | 2.80 → 2.87 | 190.50 → 192.42 |
| Albania | 227,661 → 223,722 | 71.33 → 69.67 | 5.92 → 6.08 | 219.54 → 219.41 |

Queries were Escaldes, Canillo, Andorra, hotel, Soldeu, restaurant and
Tirana, Durres, Hotel, Berat, Shkoder, Vlore. The cold results show
lower transfer with similar latency. Reusing the same engine matters
for adjacent hits. In an Andorra test, a second preview request consumed
1,088 instead of 17,389 bytes, and detail reads consumed 3,058 instead
of 31,225. Five simultaneous selections used nine requests instead of
twenty, increasing payload from 12,718 to 13,128 bytes.

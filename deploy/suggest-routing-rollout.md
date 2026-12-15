# Range-addressed suggestion routing

The Rust finalizer merges the private suggestion files for each shard into
an `rfsuggestroute-v2` root. Its `rflexicon-v2` directory lets clients read a
prefix segment followed by only the necessary authority ranges.

Follow the [installation instructions](../README.md#setup). When a complete
set of native shards and their private build files is available, run the
following from the checkout with the scheduled worker stopped.

```sh
INDEX_LOG_FILE=logs/suggest-routing.log scripts/nightly.sh --finalize-only --prune --max-hours 8
```

Verify the new root with curl and jq.

```sh
curl -fsS https://osm.rangefind.dev/manifest.min.json | jq -e '
  .suggest_routing.authority.autocomplete |
  .format == "rflexicon-v2" and .segments.directory != null
  and .segments.pack_dir != null and .root.bytes > 0'
```

A cold suggestion should fetch the small root and segment directory,
then request ranges from the immutable lexicon and authority packs.
The reader test in `native/tests/reader.rs` exercises autocomplete before
a generation update. To disable root suggestion routing for one run, use
`--no-suggest-routing`. Readers may need to query more shards.

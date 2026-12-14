// Optional differential test for two complete, single-generation shards built
// from identical inputs. Decode via the installed Rangefind JS library. This
// intentionally holds both dictionaries in memory, so use small benchmarks.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { gunzipSync } from "node:zlib";
const runtime = import.meta.resolve("rangefind/node");
const { parseDirectoryRoot, parseDirectoryPage } = await import(new URL("directory.js", runtime));
const { parsePostingSegment, decodePostings, decodePostingBytes } = await import(new URL("codec.js", runtime));
const { parseAuthorityShard } = await import(new URL("authority_codec.js", runtime));

function decode(dir, authority) {
  const manifest = JSON.parse(readFileSync(join(dir, "manifest.min.json")));
  const directory = authority ? manifest.authority.directory : manifest.directory;
  const packs = new Map();
  function open(name) {
    if (!packs.has(name)) packs.set(name, readFileSync(join(dir, name)));
    return packs.get(name);
  }
  function expand(pointer, prefix) {
    const bytes = open(prefix + "/" + pointer.pack);
    return gunzipSync(bytes.subarray(pointer.offset, pointer.offset + pointer.length));
  }
  const rows = new Map();
  const root = parseDirectoryRoot(gunzipSync(open(directory.root)));
  for (const page of root.pages) {
    const data = gunzipSync(open(directory.pages + page.file));
    const entries = parseDirectoryPage(data, { packTable: directory.pack_table });
    for (const pointer of entries.values()) {
      const bytes = expand(pointer, authority ? "authority/packs" : "terms/packs");
      if (authority) {
        for (const [key, entry] of parseAuthorityShard(bytes).entries) {
          assert.ok(!rows.has(key), "duplicate authority key");
          rows.set(key, [entry.total, entry.rows, entry.autocompleteWeight]);
        }
      } else {
        const segment = parsePostingSegment(bytes, manifest);
        for (const [term, entry] of segment.terms) {
          assert.ok(!rows.has(term), "duplicate term");
          rows.set(term, entry.external
            ? entry.blocks.flatMap(b => [...decodePostingBytes(expand(b.range, "terms/block-packs"), b)])
            : [...decodePostings(segment, entry)]);
        }
      }
    }
  }
  return rows;
}

const [reference, native] = process.argv.slice(2);
assert.ok(reference && native, "usage: node tests/parity.mjs <JS shard> <Rust shard>");
for (const authority of [false, true]) {
  const expected = decode(reference, authority);
  const actual = decode(native, authority);
  assert.equal(actual.size, expected.size);
  for (const [key, rows] of expected) assert.deepEqual(actual.get(key), rows, key);
  console.log("Verified", actual.size, authority ? "authority keys" : "posting lists");
}

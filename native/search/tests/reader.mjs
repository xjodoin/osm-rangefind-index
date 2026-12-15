// Test only. Run from native/search with `node tests/reader.mjs` after npm ci.
// Optional positional arguments check GC coverage on larger generated shards.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { gzipSync } from "node:zlib";
import { createNodeSearch } from "rangefind/node";
import { searchOsmQuery } from "rangefind/osm";
import {
  createProtections,
  isProtectedObject,
  protectSearchManifest,
} from "../../../scripts/lib/r2_gc.mjs";

async function checkGc(dir) {
  const protections = createProtections();
  const prefix = "shards/test/";
  const read = async path => JSON.parse(readFileSync(join(dir, path.slice(prefix.length))));
  await protectSearchManifest(prefix + "manifest.min.json", read, protections);
  for (const path of readdirSync(dir, { recursive: true })) {
    if (/\.bin(?:\.gz)?$/.test(path)) {
      assert.ok(isProtectedObject(prefix + path, protections), "unprotected " + path);
    }
  }
}
for (const dir of process.argv.slice(2)) await checkGc(dir);

const requestedSize = Number(process.env.RF_DOC_PAGE_SIZE);
const grouped = [8, 16, 32].includes(requestedSize);
const adaptive = grouped && process.env.RF_ADAPTIVE_DOC_PAGES === "true";
const mixed = adaptive && process.env.RF_MIXED_DOC_PAGES === "true";
const numeric = mixed && process.env.RF_NUMERIC_DOC_DELTAS === "true";
const work = mkdtempSync(join(tmpdir(), "rf-native-reader-"));
try {
  const input = join(work, "places.gz");
  const source = join(work, "index");
  const rows = [
    { name: "Montréal", aliases: ["Montreal"], category: "place", type: "city", population: 1500000 },
    { name: "Café Rose", category: "amenity", type: "cafe", street: "Rue Barbier", house_number: "10",
      city: "Montréal", postcode: "H3S 4C4", address: "10 Rue Barbier", address_search: "10 rue Barbier Montreal" },
  ];
  // Force branch directories, compressed postings, and category-cell routing.
  for (let i = 0; i < 16500; i++) {
    rows.push({ name: "Demo " + i, type: i % 3 ? "restaurant" : "bakery", category: "amenity" });
  }
  const docs = rows.map((row, i) => {
    const lat = 45.5 + i * 0.00001;
    const lon = -73.5;
    return { id: "node/" + (i + 1), ...row, search_name: row.name, lat, lon, geo_lat: lat, geo_lon: lon };
  });
  // An empty facet chunk between populated chunks must never match a
  // filter. Include codes beyond the first 32 bits and a multivalued row.
  for (let i = 0; i < 40; i++) docs[i].details = { brand: "Brand " + i };
  docs[4096].details = { brand: ["Brand 39", "Brand 0"] };
  if (mixed) {
    for (const i of [0, 1002, 1003, 1004, 16501]) {
      docs[i].geometry = { type: "Point", coordinates: [docs[i].lon, docs[i].lat] };
    }
  }
  writeFileSync(input, gzipSync(docs.map(row => JSON.stringify(row)).join("\n")));
  execFileSync("cargo", ["run", "--release", "--example", "build", "--", input, source, join(work, "stats"), "32", String(!grouped)],
    { cwd: new URL("../", import.meta.url), stdio: "inherit",
      env: mixed ? { ...process.env, RF_OSM_DOCS: "1003" } : process.env });
  await checkGc(source);
  const manifest = JSON.parse(readFileSync(join(source, "manifest.min.json")));
  assert.equal(manifest.meta.region, "example");
  assert.equal(manifest.geo.fields.location.levels, 2);
  assert.equal(manifest.features.geoCategoryCells, true);
  assert.equal(manifest.features.geoCapsules, !grouped);
  if (grouped) {
    const size = manifest.docs.pages.page_size;
    if (adaptive) {
      assert.ok([8, 16, 32].includes(size));
      assert.equal(manifest.id_map_format, "rf-id-map-ordinal-v1");
    } else {
      assert.equal(size, requestedSize);
    }
    assert.equal(manifest.docs.pages.numeric_deltas, numeric ? "zigzag-i32-e7-v1" : undefined);
    assert.equal(manifest.docs.extras?.numeric_deltas, undefined);
    const count = mixed ? Math.ceil(1003 / size) + Math.ceil((docs.length - 1003) / manifest.docs.pages.segments[1].page_size) : Math.ceil(docs.length / size);
    assert.equal(manifest.docs.pages.pointers.count, count);
    assert.equal(manifest.docs.pointers, undefined);
  }
  const client = await createNodeSearch({ source });
  if (adaptive) {
    assert.deepEqual(manifest.initial_results[0].aliases, docs[0].aliases);
    const [first] = await client.hydrateRows([[0, 0]], { preferDocPages: false });
    assert.deepEqual(first.aliases, docs[0].aliases);
  }
  if (mixed) {
    const selected = [0, 39, 40, 1002, 1003, 1004, 4096, 16501, 0];
    const rows = selected.map(i => [i, 0]);
    const previews = await client.hydrateRows(rows, { preview: true });
    const complete = await client.hydrateRows(rows);
    for (const [i, index] of selected.entries()) {
      assert.equal(complete[i].id, docs[index].id);
      assert.equal(complete[i].lat, docs[index].lat);
      assert.equal(complete[i].lon, docs[index].lon);
      assert.equal(previews[i].id, docs[index].id);
      assert.equal(previews[i].geometry, undefined);
      assert.equal(previews[i].details, undefined);
      assert.equal(Boolean(previews[i].detailsPending), Boolean(docs[index].geometry || docs[index].details));
      assert.deepEqual(complete[i].geometry, docs[index].geometry);
      assert.deepEqual(complete[i].details, docs[index].details);
      assert.ok(!("_extra" in previews[i]) && !("_extra" in complete[i]));
    }
  }
  const branded = await client.search({ q: "demo", filters: { facets: { brand: ["Brand 39"] } }, size: 10 });
  assert.deepEqual(branded.results.map(row => row.index).sort((a, b) => a - b), [39, 4096]);
  const text = await client.search({ q: "cafe rose" });
  assert.equal(text.results[0].id, "node/2");
  assert.equal(text.results[0].postcode, "H3S 4C4");
  const suggest = await client.suggest({ q: "mon" });
  assert.equal(suggest.suggestions[0].text ?? suggest.suggestions[0].display, "Montreal");
  const addr = await client.searchAddressAuthority({ q: "10 Rue Barbier" });
  assert.equal(addr.results[0].id, "node/2");
  const sorted = await client.search({ q: "", size: 5, sort: { field: "population", order: "desc" } });
  assert.equal(sorted.results[0].name, "Montréal");
  const near = { lat: 45.5, lon: -73.5 };
  const filters = { facets: { type: ["restaurant"] } };
  const nearby = await client.search({ q: "", geo: { near, sort: "distance" }, filters, size: 4 });
  assert.deepEqual(nearby.results.map(row => row.id), ["node/4","node/5","node/7","node/8"]);
  const osm = await searchOsmQuery(client, { q: "cafe", ...near, limit: 3 });
  assert.equal(osm.results[0].id, "node/2");
  const popular = await client.search({ q: "demo", filters, size: 10 });
  assert.equal(popular.results.length, 10);
  assert.ok(popular.results.every(row => row.type === "restaurant"));
  const fresh = join(work, "fresh.gz");
  const updated = join(work, "updated");
  docs[1] = { ...docs[1], name: "Bistro Bleu", search_name: "Bistro Bleu" };
  docs.push({ ...docs[0], id: "node/new", name: "Townsville", search_name: "Townsville", aliases: [] });
  writeFileSync(fresh, gzipSync(docs.map(row => JSON.stringify(row)).join("\n")));
  execFileSync("cargo", ["run", "--release", "--example", "update", "--",
    source, input, fresh, updated, join(work, "stats", "scoring-stats.json")],
    { cwd: new URL("../", import.meta.url), stdio: "inherit" });
  await checkGc(updated);
  const increment = await createNodeSearch({ source: updated });
  const changed = await increment.search({ q: "bistro bleu" });
  assert.equal(changed.results[0].id, "node/2");
  assert.equal(changed.results[0].generation, 1);
  const added = await increment.search({ q: "townsville" });
  assert.equal(added.results[0].id, "node/new");
  const removed = await increment.search({ q: "cafe rose" });
  assert.equal(removed.results.length, 0);
} finally {
  rmSync(work, { recursive: true, force: true });
}

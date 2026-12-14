import assert from "node:assert/strict";
import test from "node:test";
import { mkdtempSync, readFileSync, readdirSync, rmSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { buildRouteGraph } from "rangefind/route/build";
import {
  collectManifestProtections,
  collectRoadCatalogProtections,
  createProtections,
  generationManifestPath,
  isProtectedObject,
  protectSearchManifest,
  protectRoadIndex,
  updateCandidateState
} from "../scripts/lib/r2_gc.mjs";

test("collects exact paths, content-addressed names, and directory prefixes", () => {
  const protections = createProtections();
  collectManifestProtections({
    directory: {
      root: "terms/directory-root.abc.bin.gz",
      pages: "terms/directory-pages/",
      pack_table: ["0000.current.bin.gz"]
    },
    docs: { pointers: { file: "docs/pointers/current.bin" } }
  }, "shards/quebec/manifest.min.json", protections);

  assert.equal(isProtectedObject("shards/quebec/terms/directory-root.abc.bin.gz", protections), true);
  assert.equal(isProtectedObject("shards/quebec/terms/packs/0000.current.bin.gz", protections), true);
  assert.equal(isProtectedObject("shards/quebec/terms/directory-pages/0000.bin.gz", protections), true);
  assert.equal(isProtectedObject("shards/quebec/docs/pointers/current.bin", protections), true);
  assert.equal(isProtectedObject("shards/quebec/docs/packs/old.bin", protections), false);
});

test("protects binary lexicon hot-list namespaces that are only referenced transitively", () => {
  const protections = createProtections();
  collectManifestProtections({
    authority: {
      autocomplete: {
        hot_prefixes: 1330,
        directory: { file: "authority/lexicon-root.current.bin.gz" }
      }
    }
  }, "shards/quebec/manifest.gen0000.min.json", protections);
  collectManifestProtections({
    suggest_routing: {
      authority: {
        autocomplete: {
          hot_prefixes: 2048,
          root: { file: "authority/lexicon-root.current.bin.gz" }
        }
      }
    }
  }, "manifest.min.json", protections);

  assert.equal(isProtectedObject("shards/quebec/authority/hot/live.bin.gz", protections), true);
  assert.equal(isProtectedObject("authority/hot/live.bin.gz", protections), true);
  assert.equal(isProtectedObject("shards/quebec/gen-0001/authority/hot/old.bin.gz", protections), false);
});

test("protects live route prefixes whose pack table is stored in a binary root", () => {
  const protections = createProtections();
  collectRoadCatalogProtections({
    indexes: [
      { base: "routes/car/quebec/" },
      { base: "routes/bike/ontario/" },
      { base: "../unsafe/" }
    ]
  }, "routes/catalog.json", protections);
  assert.equal(isProtectedObject("routes/car/quebec/shards/00/pack.live.bin", protections), true);
  assert.equal(isProtectedObject("routes/bike/ontario/root.live.bin.gz", protections), true);
  assert.equal(isProtectedObject("routes/car/alberta/root.old.bin.gz", protections), false);
  assert.equal(isProtectedObject("unsafe/object.bin", protections), false);
});

test("requires a continuously unreferenced grace period before deletion", () => {
  const protections = createProtections();
  protections.basenames.add("live.bin");
  const objects = [
    { path: "shards/q/docs/packs/live.bin", size: 10, modTime: "2020-01-01T00:00:00Z" },
    { path: "shards/q/docs/packs/orphan.0123456789abcdef01234567.bin", size: 20, modTime: "2020-01-01T00:00:00Z" },
    { path: "manifest.min.json", size: 30, modTime: "2020-01-01T00:00:00Z" }
  ];
  const first = updateCandidateState({
    objects,
    protections,
    previous: {},
    now: "2026-07-01T00:00:00Z",
    graceMs: 7 * 86400_000
  });
  assert.deepEqual(first.eligible, []);
  assert.equal(first.summary.pendingObjects, 1);

  const second = updateCandidateState({
    objects,
    protections,
    previous: first.candidates,
    now: "2026-07-08T00:00:01Z",
    graceMs: 7 * 86400_000
  });
  assert.deepEqual(second.eligible, ["shards/q/docs/packs/orphan.0123456789abcdef01234567.bin"]);
  assert.equal(second.summary.eligibleBytes, 20);
});

test("drops a candidate as soon as a manifest references it again", () => {
  const protections = createProtections();
  protections.basenames.add("restored.bin.gz");
  const result = updateCandidateState({
    objects: [{ path: "text-routing/packs/restored.bin.gz", size: 99 }],
    protections,
    previous: { "text-routing/packs/restored.bin.gz": { firstSeenAt: "2026-01-01T00:00:00Z" } },
    now: "2026-07-10T00:00:00Z",
    graceMs: 86400_000
  });
  assert.deepEqual(result.candidates, {});
  assert.deepEqual(result.eligible, []);
});

test("resolves both generation manifest declaration styles", () => {
  assert.equal(
    generationManifestPath("shards/quebec/", { path: "gen-0001/", manifest: "gen-0001/manifest.min.json" }),
    "shards/quebec/gen-0001/manifest.min.json"
  );
  assert.equal(
    generationManifestPath("shards/quebec/", { path: "gen-0001/", manifest: "manifest.min.json" }),
    "shards/quebec/gen-0001/manifest.min.json"
  );
  assert.equal(
    generationManifestPath("shards/quebec/", { path: "../other/", manifest: "manifest.min.json" }),
    null
  );
});

test("protects full-only pack tables across generation zero and incremental builds", async () => {
  const base = "shards/q/";
  const compact = { engine: "rangefind", version: 1, built_at: "2026-12-01", total: 100 };
  const packs = { docValues: ["dv.bin"], docValueSorted: ["sort.bin"], filterBitmaps: ["filter.bin"], facets: ["facet.bin"] };
  const files = {
    "manifest.min.json": { ...compact, generations: [{ manifest: "manifest.gen0000.min.json" }, { path: "gen-0001/" }] },
    "manifest.gen0000.min.json": compact,
    "manifest.gen0000.json": { ...compact, object_store: { pack_table: packs } },
    "gen-0001/manifest.min.json": { ...compact, lazy_manifests: { full: "manifest.full.json" } },
    "gen-0001/manifest.json": { ...compact, object_store: { pack_table: { docs: ["new.bin"] } } },
    "gen-0001/manifest.full.json": { ...compact, object_store: { pack_table: { docs: ["lazy.bin"] } } }
  };
  const protections = createProtections();
  const scan = () => protectSearchManifest(base + "manifest.min.json", async path => files[path.slice(base.length)], protections);
  await scan();
  for (const name of [...Object.values(packs).flat(), "new.bin", "lazy.bin"]) {
    assert.equal(isProtectedObject(base + "packs/" + name, protections), true);
  }
  for (const name of ["segments/s000001/postings.bin", "doc-values/checksums.abc.bin"]) {
    assert.equal(isProtectedObject(base + name, protections), true);
  }
  files["manifest.gen0000.min.json"] = { ...compact, lazy_manifests: { doc_values: "doc-values/manifest.json.gz" } };
  files["manifest.gen0000.json"].object_store.pack_table = {};
  await assert.rejects(scan, /inconsistent/);
  files["manifest.gen0000.json"].object_store.pack_table = packs;
  files["manifest.gen0000.json"].total++;
  await assert.rejects(scan, /inconsistent/);
  delete files["manifest.gen0000.json"];
  await assert.rejects(scan, /Incomplete/);
  files["manifest.gen0000.min.json"] = files["manifest.min.json"];
  await assert.rejects(scan, /Invalid generations/);
});

test("decodes a real route root, retains its live packs and retires only stale content", async t => {
  const dir = mkdtempSync(join(tmpdir(), "r2-graph-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  buildRouteGraph({
    profile: "car", names: ["", "Street"], classes: ["local"],
    nodeLat: Int32Array.of(450000000, 450010000), nodeLon: Int32Array.of(-730000000, -730010000),
    edgeFrom: Uint32Array.of(0, 1), edgeTo: Uint32Array.of(1, 0),
    edgeWeightDs: Uint32Array.of(5, 5), edgeDistDm: Uint32Array.of(10, 10),
    edgeName: Uint32Array.of(1, 1), edgeClass: Uint8Array.of(0, 0),
    geomOffsets: Uint32Array.of(0, 0, 0), geomBytes: new Uint8Array()
  }, dir);
  const base = "routes/car/q/";
  const read = path => readFileSync(join(dir, path.slice(base.length)));
  const index = { base, profile: "car", manifest: JSON.parse(read(base + "manifest.json")) };
  const protections = createProtections();
  collectRoadCatalogProtections({ indexes: [index] }, "routes/catalog.json", protections);
  const stale = base + "objects/0000.0123456789abcdef01234567.bin.gz";
  assert.equal(await protectRoadIndex(index, { getText: () => "{}" }, protections), false);
  assert.equal(isProtectedObject(stale, protections), true);
  await assert.rejects(protectRoadIndex(index, { getText: read, getBytes: () => Buffer.from("bad") }, protections), /checksum/);
  assert.equal(await protectRoadIndex(index, { getText: read, getBytes: read }, protections), true);
  assert.equal(isProtectedObject(stale, protections), false);
  for (const path of readdirSync(dir, { recursive: true }).filter(path => path !== "node-order.bin" && /\.bin(\.gz)?$/.test(path))) {
    assert.equal(isProtectedObject(base + path, protections), true, path);
  }
  const day = 86400_000;
  const scan = (now, previous) => updateCandidateState({
    now, previous, protections, graceMs: 7 * day, roadGraceMs: 10 * day,
    objects: [{ path: stale, size: 42 }, { path: base + "unexpected.bin", size: 5 }]
  });
  const first = scan("2026-12-01");
  assert.equal(first.summary.pendingRoadBytes, 42);
  assert.deepEqual(scan("2026-12-08", first.candidates).eligible, []);
  assert.deepEqual(scan("2026-12-11", first.candidates).eligible, [stale]);
});

test("a replacement at the same key restarts grace and foreign objects stay out of scope", () => {
  const original = { path: "shards/q/docs/packs/0001.0123456789abcdef01234567.bin.gz", size: 99, etag: "a", modTime: "2026-11-01" };
  const scan = (now, previous, changes) => updateCandidateState({
    now, previous, protections: createProtections(), graceMs: 7 * 86400_000,
    objects: [{ ...original, ...changes }, { path: "archive/" + original.path, size: 10 }]
  });
  const first = scan("2026-12-01");
  assert.equal(first.summary.pendingObjects, 1);
  for (const changes of [{ size: 1 }, { etag: "b" }, { modTime: "2026-12-03" }]) {
    assert.deepEqual(scan("2026-12-09", first.candidates, changes).eligible, []);
  }
});

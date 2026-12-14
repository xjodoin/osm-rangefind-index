// Test-only interoperability oracle against a separately installed reader.
// Run after building the release example. The argument is the Monaco PBF.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, readdirSync, rmSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { gunzipSync } from "node:zlib";

const pbf = process.argv[2];
assert.ok(pbf, "usage: node tests/reader.mjs path/to/monaco.osm.pbf");
const exe = fileURLToPath(new URL("../../target/release/examples/build_roads", import.meta.url));
const lib = process.env.RF_READER ||
  dirname(createRequire(import.meta.url).resolve("rangefind/package.json"));
const { openRouteGraphDir } = await import(join(lib, "src/route_graph_node.js"));
const {
  decodeRouteRoot, decodeRouteCell, decodeRouteGeometry,
  decodeRouteOverlay, decodeRouteTopSlice,
} = await import(join(lib, "src/route_graph.js"));
const { decodeRoutePortalIds, decodeRoutePortalRecords } =
  await import(join(lib, "src/route_portals.js"));

const hash = data => createHash("sha256").update(data).digest("hex");
function readBlock(bytes, { offset, length, checksum, logicalLength }) {
  const compressed = bytes.subarray(offset, offset + length);
  assert.equal(compressed.length, length);
  assert.equal(hash(compressed), checksum.value ?? checksum);
  const data = gunzipSync(compressed);
  if (logicalLength != null) assert.equal(data.length, logicalLength);
  return data;
}

const config = {
  portalRegions: [{ id: "neighbor", bbox: [43, 7, 44, 8] }],
  shards: 2,
  leafNodes: 100,
  fanout: 2,
  topMaxCells: 2,
  packBytes: 65536,
  timeBuckets: [{
    name: "rush",
    rules: [{ dayMask: 31, startHour: 7, endHour: 9 }],
    classFactors: { primary: 1.2, secondary: 1.15 },
  }],
};
const tmp = mkdtempSync(join(tmpdir(), "rf-reader-"));
try {
  const shared = join(tmp, "shared");
  const { ROAD_CACHE_DIR, ...directEnv } = process.env;
  const env = { ...directEnv, ROAD_CACHE_DIR: join(tmp, "private") };
  const previous = structuredClone(config);
  previous.timeBuckets[0].classFactors.primary = 1.8;
  previous.portalRegions = [];
  execFileSync(exe, [pbf, join(tmp, "seed"), "all", JSON.stringify(previous)], { env });
  execFileSync(exe, [pbf, shared, "all", JSON.stringify(config)], { env });
  assert.ok(readdirSync(env.ROAD_CACHE_DIR).some(name => name.endsWith(".cache")));
  for (const profile of ["car", "bike", "foot"]) {
    const dir = join(tmp, profile);
    const build = () => JSON.parse(execFileSync(exe, [pbf, dir, profile, JSON.stringify(config)], { env: directEnv }));
    const first = build();
    assert.deepEqual(build(), first, "graph build should be deterministic");
    const read = name => readFileSync(join(dir, name));
    const cached = join(shared, profile);
    const entries = path => readdirSync(path, { recursive: true, withFileTypes: true })
      .filter(item => item.isFile())
      .map(item => join(item.parentPath, item.name).slice(path.length + 1))
      .sort();
    const files = entries(dir);
    assert.deepEqual(entries(cached), files);
    for (const name of files) {
      assert.deepEqual(readFileSync(join(cached, name)), read(name), "shared input changed " + name);
    }
    const manifest = JSON.parse(read("manifest.json"));
    assert.deepEqual(first, manifest);
    assert.equal(manifest.shards, 2);
    assert.deepEqual(manifest.buckets, ["base", "rush"]);

    const portals = read(manifest.portals.file);
    const neighbor = manifest.portals.neighbors.neighbor;
    const ids = decodeRoutePortalIds(readBlock(portals, neighbor.ids));
    const records = decodeRoutePortalRecords(readBlock(portals, neighbor.records));
    assert.equal(ids.length, manifest.portalCandidates);
    assert.ok(ids.length > 0);
    assert.deepEqual(records.ids, ids);
    assert.ok(records.latE7.every(n => n >= 43e7 && n <= 44e7));
    assert.ok(records.lonE7.every(n => n >= 7e7 && n <= 8e7));

    const root = decodeRouteRoot(gunzipSync(read(manifest.root)));
    const object = (index, pointer) => {
      const { dir, packs } = root.shards[index];
      return readBlock(read(join(dir, packs[pointer.packIndex])), pointer);
    };
    for (const leaf of root.leaves) {
      decodeRouteCell(object(leaf.shardIndex, leaf.pointer));
      decodeRouteGeometry(object(leaf.shardIndex, leaf.geometryPointer));
    }
    for (const level of root.levels) {
      for (const cell of level) {
        assert.equal(cell.pointers.length, 2);
        for (const p of cell.pointers) decodeRouteOverlay(object(cell.shardIndex, p));
      }
    }
    for (const slice of root.topOverlay.cells) {
      assert.equal(slice.pointers.length, 2);
      for (const p of slice.pointers) decodeRouteTopSlice(object(root.topOverlay.shardIndex, p));
    }
    const graph = await openRouteGraphDir(dir);
    for (const bucket of manifest.buckets) {
      const result = await graph.route({
        from: {lat: 43.7301, lon: 7.4202},
        to: {lat: 43.7501, lon: 7.4380},
        bucket,
      });
      assert.ok(result.seconds > 0 && result.distanceMeters > 0 && result.geometry.length > 1);
    }
    console.log(profile, "passed", root.leaves.length, "leaves and", ids.length, "portals");
  }
} finally {
  rmSync(tmp, { recursive: true, force: true });
}

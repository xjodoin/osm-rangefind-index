// Differential test only. Both indexes are opened through Rangefind's
// independent positional reader, with identical deterministic query pairs.
import assert from "node:assert/strict";
import { readFileSync, readdirSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import { join, dirname } from "node:path";
import { isDeepStrictEqual } from "node:util";
import { gunzipSync } from "node:zlib";

const [reference, candidate, count = "8"] = process.argv.slice(2);
const samples = Number(count);
assert.ok(reference && candidate && Number.isSafeInteger(samples) && samples > 0,
  "usage: node tests/compare.mjs reference candidate [samples-per-profile]");
const lib = process.env.RF_READER ||
  dirname(createRequire(import.meta.url).resolve("rangefind/package.json"));
const { openRouteGraphDir } = await import(join(lib, "src/route_graph_node.js"));
const { readRoadGraph } = await import(join(lib, "scripts/osm_road_graph.mjs"));
const { decodeRouteRoot } = await import(join(lib, "src/route_graph.js"));

function bytes(dir) {
  return readdirSync(dir, { recursive: true })
    .filter(name => name !== "node-order.bin")
    .map(name => statSync(join(dir, name)))
    .reduce((n, stat) => n + (stat.isFile() ? stat.size : 0), 0);
}
function root(dir) {
  const manifest = JSON.parse(readFileSync(join(dir, "manifest.json")));
  return decodeRouteRoot(gunzipSync(readFileSync(join(dir, manifest.root))));
}

for (const profile of (process.env.PROFILES || "car,bike,foot").split(",")) {
  const ref = await readRoadGraph(join(reference, profile + ".graph.bin"));
  const dirs = [reference, candidate].map(dir => join(dir, profile));
  const graphs = await Promise.all(dirs.map(dir => openRouteGraphDir(dir)));
  const roots = dirs.map(root);
  assert.equal(roots[0].nodeCount, roots[1].nodeCount);
  assert.equal(roots[0].edgeCount, roots[1].edgeCount);
  // This checks the format's three source columns (nodeLat, edgeFrom and
  // edgeWeightDs). Query comparison below checks the routed payload too.
  assert.equal(roots[0].sourceHash, roots[1].sourceHash);

  let seed = 911;
  function point() {
    seed = (Math.imul(1664525, seed) + 1013904223) >>> 0;
    const i = seed % ref.nodeLat.length;
    return { lat: ref.nodeLat[i] / 1e7, lon: ref.nodeLon[i] / 1e7 };
  }

  const mismatches = {};
  let success = 0;
  for (let i = 0; i < samples; i++) {
    const params = { from: point(), to: point() };
    const [a, b] = await Promise.all(graphs.map(graph => graph.route(params)));
    assert.ok(a?.geometry?.length && a.distanceMeters > 0);
    let ok = true;
    for (const key of ["seconds", "distanceMeters", "geometry", "steps", "edges", "speedLimits", "junctions"]) {
      if (isDeepStrictEqual(a[key], b[key])) continue;
      if (process.env.DIFF && !mismatches[key]) {
        try {
          assert.deepEqual(b[key], a[key]);
        } catch (err) {
          console.error(params, key, err.message.slice(0, 500));
        }
      }
      mismatches[key] = (mismatches[key] || 0) + 1;
      ok = false;
    }
    if (ok) success++;
  }
  console.log({
    profile, nodes: roots[0].nodeCount, edges: roots[0].edgeCount,
    bytes: dirs.map(bytes), success, mismatches
  });
  if (success !== samples) process.exitCode = 1;
}

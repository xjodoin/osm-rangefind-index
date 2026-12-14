#!/usr/bin/env node

import { createHash } from "node:crypto";
import { mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { dirname, join, posix, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  collectManifestProtections,
  collectRoadCatalogProtections,
  createProtections,
  protectRoadIndex,
  protectSearchManifest,
  updateCandidateState
} from "./lib/r2_gc.mjs";
import { acquireProcessLock } from "./lib/process_lock.mjs";
import { createR2Store } from "./lib/r2_store.mjs";

const projectRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");

function parseArgs(argv) {
  const args = {
    apply: false,
    graceDays: 7,
    statePath: join(projectRoot, "work/r2-gc-state.json"),
    reportPath: join(projectRoot, "work/r2-gc-last-report.json")
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--apply") args.apply = true;
    else if (arg === "--grace-days") args.graceDays = Number(argv[++i]);
    else if (arg === "--state") args.statePath = resolve(argv[++i]);
    else if (arg === "--report") args.reportPath = resolve(argv[++i]);
    else throw new Error(`Unknown argument: ${arg}`);
  }
  if (!Number.isFinite(args.graceDays) || args.graceDays < 7) throw new Error("--grace-days must be at least 7.");
  args.roadGraceDays = Math.max(args.graceDays, Number(process.env.ROAD_OBJECT_PRUNE_GRACE_DAYS || 7));
  if (!Number.isFinite(args.roadGraceDays)) throw new Error("Invalid ROAD_OBJECT_PRUNE_GRACE_DAYS");
  return args;
}

function loadJson(path, fallback) {
  try {
    return JSON.parse(readFileSync(path, "utf8"));
  } catch {
    return fallback;
  }
}

function saveJson(path, data) {
  const tmp = path + ".tmp";
  writeFileSync(tmp, JSON.stringify(data));
  renameSync(tmp, path);
}

function manifestReader(store, objects) {
  const etags = new Map();
  for (const object of objects) {
    if (object.path.endsWith(".json") && object.etag) etags.set(object.path, object.etag);
  }
  const read = async path => {
    if (!path.startsWith("shards/") || posix.normalize(path) !== path) throw new Error(`Unsafe manifest path: ${path}`);
    const etag = etags.get(path);
    // Local manifests survive shard cleanup. Reuse only an exact match
    // with the remote object's single-part ETag, otherwise read R2.
    if (/^"[a-f0-9]{32}"$/u.test(etag)) {
      let local;
      try {
        local = readFileSync(join(projectRoot, "work/public/rangefind", path));
      } catch (error) {
        if (error.code !== "ENOENT") throw error;
      }
      if (local && createHash("md5").update(local).digest("hex") === etag.slice(1, -1)) {
        return JSON.parse(local.toString("utf8"));
      }
    }
    return JSON.parse(await store.getText(path));
  };
  read.sameContent = (a, b) => etags.has(a) && etags.get(a) === etags.get(b);
  return read;
}

async function parallelMap(values, concurrency, fn) {
  const results = new Array(values.length);
  let cursor = 0;
  await Promise.all(Array.from({ length: Math.min(concurrency, values.length) }, async () => {
    while (cursor < values.length) {
      const index = cursor++;
      results[index] = await fn(values[index], index);
    }
  }));
  return results;
}

async function loadProtections(store, objects) {
  const protections = createProtections();
  const rootPath = "manifest.min.json";
  const rootText = await store.getText(rootPath);
  const root = JSON.parse(rootText);
  collectManifestProtections(root, rootPath, protections);
  if (root.format !== "rangefind-sharded-v1" || !Array.isArray(root.shards) || !root.shards.length) {
    throw new Error("Invalid or empty search root; refusing cleanup");
  }
  const shards = root.shards;
  const read = manifestReader(store, objects);
  const seen = new Set();
  // Full manifests can exceed 200 MB. Bound simultaneous decodes.
  await parallelMap(shards, 2, async shard => {
    const base = shard.path || `shards/${shard.id}/`;
    const path = posix.join(base, shard.manifest || "manifest.min.json");
    if (!shard.id || seen.has(path)) throw new Error(`Invalid shard: ${path}`);
    seen.add(path);
    await protectSearchManifest(path, read, protections);
  });

  let roadCatalogText = "";
  let resolvedRoads = 0;
  try {
    roadCatalogText = await store.getText("routes/catalog.json");
  } catch (error) {
    if (Number(error?.$metadata?.httpStatusCode || 0) !== 404 && error?.name !== "NoSuchKey") throw error;
    protections.prefixes.add("routes/");
  }
  if (roadCatalogText) {
    const catalog = JSON.parse(roadCatalogText);
    if (catalog.format !== "rangefind-route-catalog-v1" || !Array.isArray(catalog.indexes) || !catalog.indexes.length) {
      throw new Error("Invalid or empty road catalog; refusing cleanup");
    }
    collectRoadCatalogProtections(catalog, "routes/catalog.json", protections);
    if (new Set(catalog.indexes.map(index => posix.normalize(index.base))).size !== catalog.indexes.length) {
      throw new Error("Duplicate route index");
    }
    await parallelMap(catalog.indexes, 6, async index => {
      if (await protectRoadIndex(index, store, protections)) resolvedRoads++;
    });
    console.log(`Resolved ${resolvedRoads}/${catalog.indexes.length} route graphs. Other live prefixes remain protected.`);
  } else {
    protections.prefixes.add("routes/");
  }

  return {
    resolvedRoads,
    protections,
    rootHash: createHash("sha256").update(rootText).update("\n").update(roadCatalogText).digest("hex"),
    shards: shards.length
  };
}

async function publicationHash(store) {
  const searchRoot = await store.getText("manifest.min.json");
  let roads = "";
  try {
    roads = await store.getText("routes/catalog.json");
  } catch (error) {
    if (Number(error?.$metadata?.httpStatusCode || 0) !== 404 && error?.name !== "NoSuchKey") throw error;
  }
  return createHash("sha256").update(searchRoot).update("\n").update(roads).digest("hex");
}

async function listObjects(store) {
  const topLevel = await store.listLevel("");
  const shardDirectory = topLevel.prefixes.find(path => path.replace(/\/$/u, "") === "shards");
  const shardPrefixes = shardDirectory ? await store.listCommonPrefixes("shards/") : [];
  const otherPrefixes = topLevel.prefixes.filter(path => path !== shardDirectory);
  const batches = await parallelMap([...shardPrefixes, ...otherPrefixes], 8, prefix => store.listObjects(prefix));
  return [...topLevel.objects, ...batches.flat()];
}

function formatBytes(bytes) {
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let value = bytes;
  let unit = units.shift();
  while (value >= 1024 && units.length) {
    value /= 1024;
    unit = units.shift();
  }
  return `${value.toFixed(value >= 10 || unit === "B" ? 0 : 1)} ${unit}`;
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  // Direct npm updates and root refreshes also use this process lock.
  const release = acquireProcessLock(join(projectRoot, "work/.lock"), { label: "Another index operation" });
  let store;
  try {
    store = createR2Store();
    await run(store, args);
  } finally {
    release();
    store?.close();
  }
}

async function run(store, args) {
  const now = new Date().toISOString();
  console.log(`[${now}] R2 GC ${args.apply ? "apply" : "dry-run"}: collecting live manifest references.`);
  const before = await publicationHash(store);
  const objects = await listObjects(store);
  const live = await loadProtections(store, objects);
  if (before !== live.rootHash) throw new Error("Publication changed during inventory");
  console.log(`[${new Date().toISOString()}] Protected ${live.protections.paths.size.toLocaleString()} exact paths, ${live.protections.basenames.size.toLocaleString()} object names, and ${live.protections.prefixes.size.toLocaleString()} directory prefixes across ${live.shards} shards.`);
  const prior = loadJson(args.statePath, { version: 1, candidates: {} });
  const planned = updateCandidateState({
    objects,
    protections: live.protections,
    previous: prior.version === 2 && prior.bucket === store.bucket && prior.prefix === store.prefix ? prior.candidates || {} : {},
    now,
    graceMs: args.graceDays * 86400_000,
    roadGraceMs: args.roadGraceDays * 86400_000
  });
  const rootHashAfter = await publicationHash(store);
  if (rootHashAfter !== live.rootHash) throw new Error("Root manifest changed during the GC scan; refusing to continue.");

  const report = {
    version: 1,
    scannedAt: now,
    mode: args.apply ? "apply" : "dry-run",
    graceDays: args.graceDays,
    roadGraceDays: args.roadGraceDays,
    bucket: store.bucket,
    prefix: store.prefix,
    rootHash: live.rootHash,
    shards: live.shards,
    resolvedRoads: live.resolvedRoads,
    listedObjects: objects.length,
    ...planned.summary,
    deletedObjects: 0,
    deletedBytes: 0
  };

  if (args.apply) {
    mkdirSync(dirname(args.statePath), { recursive: true });
    saveJson(args.statePath, { version: 2, bucket: store.bucket, prefix: store.prefix, updatedAt: now, candidates: planned.candidates });
    await store.deleteObjects(planned.eligible);
    for (const path of planned.eligible) delete planned.candidates[path];
    saveJson(args.statePath, { version: 2, bucket: store.bucket, prefix: store.prefix, updatedAt: now, candidates: planned.candidates });
    report.deletedObjects = planned.summary.eligibleObjects;
    report.deletedBytes = planned.summary.eligibleBytes;
  }

  mkdirSync(dirname(args.reportPath), { recursive: true });
  writeFileSync(args.reportPath, JSON.stringify(report, null, 2));
  console.log(`[${new Date().toISOString()}] R2 GC: ${report.protectedObjects.toLocaleString()} live immutable objects (${formatBytes(report.protectedBytes)}), ${report.pendingObjects.toLocaleString()} awaiting grace (${formatBytes(report.pendingBytes)}), ${report.eligibleObjects.toLocaleString()} eligible (${formatBytes(report.eligibleBytes)}).`);
  if (!args.apply) console.log("Dry-run only; candidate state and R2 were not changed.");
  else console.log(`Deleted ${report.deletedObjects.toLocaleString()} objects (${formatBytes(report.deletedBytes)}).`);
}

main().catch(error => {
  console.error(error);
  process.exit(1);
});

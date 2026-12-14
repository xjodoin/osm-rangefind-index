import { posix } from "node:path";
import { createHash } from "node:crypto";
import { openRouteGraph } from "rangefind/route";

const IMMUTABLE_OBJECT = /\.bin(?:\.gz)?$/u;

function safeRelativePath(value) {
  const raw = String(value || "").replace(/^\.\//u, "");
  if (raw.startsWith("/") || raw.split("/").includes("..")) return null;
  const normalized = posix.normalize(raw);
  if (!normalized || normalized === "." || normalized.startsWith("../") || normalized.startsWith("/")) return null;
  return normalized;
}

function relativeTo(base, value) {
  const relative = safeRelativePath(value);
  return relative ? safeRelativePath(posix.join(base, relative)) : null;
}

export function collectManifestProtections(manifest, manifestPath, protections) {
  const base = posix.dirname(manifestPath);
  protections.paths.add(manifestPath);

  const visit = (value, key = "") => {
    if (typeof value === "string") {
      if (IMMUTABLE_OBJECT.test(value)) {
        protections.basenames.add(posix.basename(value));
        if (value.includes("/")) {
          const path = relativeTo(base, value);
          if (path) protections.paths.add(path);
        }
      }
      if ((key === "pages" || key.endsWith("_path")) && value.endsWith("/")) {
        const prefix = relativeTo(base, value);
        if (prefix) protections.prefixes.add(`${prefix.replace(/\/$/u, "")}/`);
      }
      return;
    }
    if (Array.isArray(value)) {
      for (const item of value) visit(item, key);
      return;
    }
    if (value && typeof value === "object") {
      // Authority autocomplete roots keep their content-addressed hot-list
      // object names inside a compressed binary lexicon root. Those
      // transitive references cannot be discovered by walking manifest JSON,
      // so protect the sibling hot/ namespace whenever the manifest declares
      // that the lexicon contains hot prefixes. This covers both per-shard
      // authority indexes and the root suggest-routing authority index while
      // leaving superseded namespaces eligible for the normal grace period.
      const hotPrefixes = Number(value.hot_prefixes || 0);
      const lexiconFile = value.directory?.file || value.root?.file;
      if (hotPrefixes > 0 && typeof lexiconFile === "string") {
        const resolved = relativeTo(base, lexiconFile);
        if (resolved) protections.prefixes.add(`${posix.join(posix.dirname(resolved), "hot")}/`);
      }
      for (const [childKey, child] of Object.entries(value)) visit(child, childKey);
    }
  };

  visit(manifest);
}

export function createProtections() {
  return { paths: new Set(), basenames: new Set(), prefixes: new Set() };
}

export function collectRoadCatalogProtections(catalog, catalogPath, protections) {
  protections.paths.add(catalogPath);
  for (const index of catalog?.indexes || []) {
    const base = safeRelativePath(index?.base);
    // Keep the entire namespace protected unless we decode and validate
    // the corresponding binary root and its live pack table below.
    if (base?.startsWith("routes/") && base !== "routes/catalog.json") {
      protections.prefixes.add(`${base.replace(/\/$/u, "")}/`);
    }
  }
}

// The compact manifest omits doc values, bitmap and facet pack tables.
// A generation-zero snapshot keeps its own full manifest at the shard root.
export async function protectSearchManifest(path, read, protections, nested = false) {
  const manifest = await read(path);
  if (manifest?.engine !== "rangefind" || manifest.version !== 1) {
    throw new Error(`Unexpected search manifest: ${path}`);
  }
  collectManifestProtections(manifest, path, protections);
  if (manifest.generations !== undefined) {
    if (nested || !Array.isArray(manifest.generations) || !manifest.generations.length) {
      throw new Error(`Invalid generations in ${path}`);
    }
    for (const generation of manifest.generations) {
      const child = generationManifestPath(posix.dirname(path), generation);
      if (!child || child === path) throw new Error(`Invalid generation in ${path}`);
      await protectSearchManifest(child, read, protections, true);
    }
    return;
  }
  const fullPath = path.replace(/\.min\.json$/u, ".json");
  const full = fullPath === path ? manifest : await read(fullPath);
  const table = full?.object_store?.pack_table;
  const required = { doc_values: "docValues", doc_value_sorted: "docValueSorted",
    filter_bitmaps: "filterBitmaps", facet_dictionaries: "facets" };
  const missing = Object.entries(required).some(([lazy, group]) =>
    manifest.lazy_manifests?.[lazy] && !Array.isArray(table?.[group]));
  if (missing || !table || full.built_at !== manifest.built_at || full.total !== manifest.total) {
    throw new Error(`Incomplete or inconsistent full manifest: ${fullPath}`);
  }
  collectManifestProtections(full, fullPath, protections);
  if (manifest.lazy_manifests?.full) {
    const lazy = relativeTo(posix.dirname(path), manifest.lazy_manifests.full);
    if (!lazy) throw new Error(`Invalid full manifest path in ${path}`);
    // The two normal full manifests are identical. Check the other copy
    // separately when it differs, including wrapped generation zero.
    if (lazy !== fullPath && !read.sameContent?.(lazy, fullPath)) {
      const extra = await read(lazy);
      if (!extra?.object_store?.pack_table) throw new Error(`Incomplete manifest: ${lazy}`);
      collectManifestProtections(extra, lazy, protections);
    }
  }
}

// The route reader already understands the binary pack table. Open only
// the root. Never infer liveness from file ages or partial local mirrors.
export async function protectRoadIndex(index, store, protections) {
  const base = safeRelativePath(index.base);
  if (!base || !/^routes\/[^/]+\/[^/]+\/?$/u.test(base)) throw new Error("Invalid route prefix");
  const prefix = base.replace(/\/?$/u, "/");
  const manifest = index.manifest;
  const rootName = manifest?.root;
  if (manifest?.format !== "rfroutegraph-v1" || !/^root\.[0-9a-f]{24}\.bin\.gz$/u.test(rootName)) return false;
  const remote = JSON.parse(await store.getText(prefix + "manifest.json"));
  if (remote.root !== rootName || remote.portals?.file !== manifest.portals?.file) return false;
  const bytes = await store.getBytes(prefix + rootName);
  const digest = createHash("sha256").update(bytes).digest("hex").slice(0, 24);
  if (rootName !== `root.${digest}.bin.gz`) throw new Error(`Invalid route checksum: ${prefix}`);
  const { root } = await openRouteGraph({ io: {
    async readFile(name) {
      if (name === "manifest.json") return Buffer.from(JSON.stringify(manifest));
      if (name === rootName) return bytes;
      throw new Error(`Unexpected route file: ${name}`);
    },
    async readRange() { throw new Error("Unexpected range read during GC"); }
  } });
  if (root.profile !== index.profile || root.shards.length !== manifest.shards + 1
      || root.nodeCount !== manifest.nodes || !root.namesFile || !manifest.portals?.file) return false;
  const files = [rootName, root.namesFile, manifest.portals.file];
  if (index.portals?.file) files.push(index.portals.file);
  for (const shard of root.shards) {
    if (!safeRelativePath(shard.dir) || !Array.isArray(shard.packs)) return false;
    for (const file of shard.packs) {
      if (!safeRelativePath(file) || file !== posix.basename(file)) return false;
      files.push(posix.join(shard.dir, file));
    }
  }
  for (const file of files) {
    if (safeRelativePath(file) !== file || !IMMUTABLE_OBJECT.test(file)) return false;
    protections.paths.add(prefix + file);
  }
  protections.prefixes.delete(prefix);
  return true;
}

export function isProtectedObject(path, protections) {
  // Compressed segment manifests and binary doc-value manifests refer
  // to these files transitively. Never infer their obsolescence from JSON.
  if (path.includes("/segments/") || path.includes("/doc-values/checksums.")) return true;
  if (protections.paths.has(path) || protections.basenames.has(posix.basename(path))) return true;
  // Walk the object's parents instead of scanning thousands of prefixes.
  for (let slash = path.indexOf("/"); slash >= 0; slash = path.indexOf("/", slash + 1)) {
    if (protections.prefixes.has(path.slice(0, slash + 1))) return true;
  }
  return false;
}

function managedObject(path) {
  if (!/^(?:shards|authority|text-routing|routes)\//u.test(path)) return false;
  if (path.startsWith("routes/")) {
    return /^routes\/[^/]+\/[^/]+\/(?:(?:root|names|portals)|(?:objects|top|shards\/\d+)\/\d+)\.[0-9a-f]{24}\.bin(?:\.gz)?$/u.test(path);
  }
  return /(?:\.|\/)[0-9a-f]{24}\.bin(?:\.gz)?$/u.test(path);
}

export function updateCandidateState({ objects, protections, previous = {}, now, graceMs, roadGraceMs = graceMs }) {
  const current = {};
  const eligible = [];
  let immutableObjects = 0;
  let immutableBytes = 0;
  let protectedObjects = 0;
  let protectedBytes = 0;
  let pendingBytes = 0;
  let eligibleBytes = 0;
  let pendingRoadBytes = 0;
  const timestamp = Date.parse(now);

  for (const object of objects) {
    if (!IMMUTABLE_OBJECT.test(object.path)) continue;
    immutableObjects++;
    immutableBytes += object.size;
    if (!managedObject(object.path) || isProtectedObject(object.path, protections)) {
      protectedObjects++;
      protectedBytes += object.size;
      continue;
    }

    const known = previous[object.path];
    const sameObject = known && known.size === object.size
      && known.modTime === (object.modTime || null) && (known.etag || null) === (object.etag || null);
    const candidate = {
      firstSeenAt: (sameObject && known.firstSeenAt) || now,
      etag: object.etag || null,
      lastSeenAt: now,
      size: object.size,
      modTime: object.modTime || null
    };
    current[object.path] = candidate;
    const age = timestamp - Date.parse(candidate.firstSeenAt);
    const road = object.path.startsWith("routes/");
    if (Number.isFinite(age) && age >= (road ? Math.max(graceMs, roadGraceMs) : graceMs)) {
      eligible.push(object.path);
      eligibleBytes += object.size;
    } else {
      pendingBytes += object.size;
      if (road) pendingRoadBytes += object.size;
    }
  }

  return {
    candidates: current,
    eligible,
    summary: {
      immutableObjects,
      immutableBytes,
      protectedObjects,
      protectedBytes,
      pendingObjects: Object.keys(current).length - eligible.length,
      pendingBytes,
      pendingRoadBytes,
      eligibleObjects: eligible.length,
      eligibleBytes
    }
  };
}

export function generationManifestPath(shardBase, generation) {
  const path = String(generation.path || "");
  const declared = String(generation.manifest || "manifest.min.json");
  const safePath = path ? safeRelativePath(path) : "";
  const safeDeclared = safeRelativePath(declared);
  if ((path && !safePath) || !safeDeclared) return null;
  if (path && declared.startsWith(path)) return relativeTo(shardBase, safeDeclared);
  return relativeTo(posix.join(shardBase, safePath), safeDeclared);
}

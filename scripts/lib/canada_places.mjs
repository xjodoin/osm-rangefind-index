import {execFile} from "node:child_process";
import {mkdtemp, readFile, rm} from "node:fs/promises";
import {join, resolve} from "node:path";
import {promisify} from "node:util";

const run = promisify(execFile);
const key = "canada/places-v1.json";

// This optional download is independent of the global manifest. Never replace
// the last good copy with a partial region set or a failed hospital import.
export async function publishCanadaPlaces(store, body, root) {
  const index = JSON.parse(body);
  const expected = new Set(root.shards.filter(s => s.groups?.includes("canada")).map(s => s.id));
  if (index.version !== 1 || index.builtAt !== root.built_at || !index.hospitals?.date ||
      expected.size !== 13 || !index.rows.some(row => row[0].startsWith("qc/"))) {
    throw Error("Missing or incompatible Canadian place index");
  }
  const covered = new Set();
  for (const [id, name, shard, lat, lon, type] of index.rows) {
    if (!id || !name || !expected.has(shard) || !Number.isFinite(lat) || !Number.isFinite(lon)
        || Math.abs(lat) > 90 || Math.abs(lon) > 180) throw Error("Invalid Canadian place");
    if (type !== "hospital") covered.add(shard);
  }
  if (covered.size !== expected.size) throw Error("Incomplete Canadian place coverage");
  let condition = { ifNoneMatch: "*" };
  if (await store.exists(key)) {
    const {text, etag} = await store.getTextWithMetadata(key);
    if (text === body.toString()) return;
    const current = JSON.parse(text);
    if (!etag || current.builtAt > index.builtAt || current.hospitals.date > index.hospitals.date) {
      throw Error("Refusing to replace a newer Canadian place index");
    }
    condition = {ifMatch: etag};
  }
  await store.putBytes(key, body, condition);
}

export async function refreshCanadaPlaces(store, work, root) {
  const dir = await mkdtemp(join(work, "canada-places-"));
  try {
    const osm = join(dir, "osm.json");
    const combined = join(dir, "places.json");
    const scripts = resolve(import.meta.dirname, "..");
    await run(process.execPath, [join(scripts, "build_canada_places.mjs"), work, osm]);
    await run("python3", [join(scripts, "add_quebec_hospitals.py"), osm, combined]);
    await publishCanadaPlaces(store, await readFile(combined), root);
  } finally {
    await rm(dir, {recursive: true, force: true});
  }
}

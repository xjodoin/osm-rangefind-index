import { createInterface } from "node:readline";
import { mkdir, writeFile, readFile } from "node:fs/promises";
import { gzipSync } from "node:zlib";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { createHash } from "node:crypto";

const [folder, output] = process.argv.slice(2);
const { buildResourceIndex } = await import(process.env.RANGEFIND_OSM
  ? pathToFileURL(resolve(process.env.RANGEFIND_OSM)) : "rangefind/osm");
const groups = new Map();
for await (const line of createInterface({ input: process.stdin })) {
  const { type, ...row } = JSON.parse(line);
  if (!groups.has(type)) groups.set(type, []);
  groups.get(type).push(row);
}

const manifest = {
  version: 1, built: new Date().toISOString(),
  overture: (await readFile(join(folder, "release"), "utf8")).trim(),
  inputs: JSON.parse(await readFile(join(folder, "inputs.json"), "utf8")),
  attribution: await readFile(new URL("./NOTICE.md", import.meta.url), "utf8"),
  license: await readFile(new URL("./CDLA-Permissive-2.0.txt", import.meta.url), "utf8"),
  partitions: {}
};
await mkdir(output);
for (const type of ["pharmacy", "family_doctor", "specialist", "hospital", "clinic", "lab", "other"]) {
  const rows = groups.get(type);
  if (!rows?.length) throw Error("Missing resource type " + type);
  const data = gzipSync(JSON.stringify(buildResourceIndex(type, rows)));
  const sha256 = createHash("sha256").update(data).digest("hex");
  await writeFile(join(output, type + ".json.gz"), data);
  manifest.partitions[type] = { sha256, count: rows.length };
}
await writeFile(join(output, "manifest.json"), JSON.stringify(manifest, null, 2));

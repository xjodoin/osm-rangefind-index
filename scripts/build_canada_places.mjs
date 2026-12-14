import {createReadStream, readFileSync, writeFileSync} from "node:fs";
import {createGunzip} from "node:zlib";
import {createInterface} from "node:readline";
import {resolve} from "node:path";

// Run after the Canadian shards have been published. Only named places and
// hospitals are needed for the small in-browser locality index.
const [work = "work", output = "canada-places.json"] = process.argv.slice(2);
const root = JSON.parse(readFileSync(resolve(work, "public/rangefind/manifest.min.json")));
const shards = root.shards.filter(shard => shard.groups?.includes("canada"));
if (shards.length !== 13) throw Error("Incomplete Canada coverage");
const rows = [];
for (const {id} of shards) {
  const input = createReadStream(resolve(work, "regions", id, "data/osm-enriched-places.jsonl.gz"));
  const before = rows.length;
  for await (const line of createInterface({input: input.pipe(createGunzip())})) {
    if (!/"type":"(?:city|town|village|hospital)"/.test(line)) continue;
    const doc = JSON.parse(line);
    if (!doc.name || !Number.isFinite(doc.lat) || !Number.isFinite(doc.lon)) continue;
    if (doc.type !== "hospital" && doc.category !== "place") continue;
    rows.push([doc.id, doc.name, id, doc.lat, doc.lon, doc.type, Number(doc.population) || 0,
      doc.type === "hospital" ? doc.city || "" : ""]);
  }
  if (rows.length === before) throw Error("No localities for " + id);
  console.log(id, rows.length - before);
}
rows.sort((a, b) => b[6] - a[6] || a[0].localeCompare(b[0]));
writeFileSync(output, JSON.stringify({version: 1, builtAt: root.built_at, attribution: "© OpenStreetMap contributors", rows}));

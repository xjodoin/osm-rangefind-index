// Optional, test-only compatibility oracle. Build the Rust example first
// with cargo build --release --example compare and install the reference
// indexer's dependencies with npm ci before running node tests/compare.mjs.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { createReadStream, createWriteStream, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pipeline } from "node:stream/promises";
import { fileURLToPath } from "node:url";
import { gzipSync, createGunzip, createGzip } from "node:zlib";
import { augmentOsmWithAddressSources, createJsonlAddressSource, normalizeExternalAddressRecord, parseDelimitedRows } from "rangefind/osm/node";
import { addressSourceAdapterOptions, partitionAddressSourceSpatially, spatialPartitionForRegion } from "../../../scripts/lib/address_sources.mjs";

const binary = fileURLToPath(new URL("../../target/release/examples/compare", import.meta.url));
const workspace = mkdtempSync(join(tmpdir(), "rf-address-compare-"));
const reference = join(workspace, "reference");
const native = join(workspace, "native");
const archive = process.argv[2] ? resolve(process.argv[2]) : null;
const readProject = file => JSON.parse(readFileSync(new URL("../../../" + file, import.meta.url), "utf8"));
const regions = archive ? readProject("regions.json").regions.filter(r => r.groups?.includes("canada"))
  .sort((a, b) => Number(b.id === "quebec") - Number(a.id === "quebec")) : [
  { id: "quebec", bbox: [44, -80, 63, -57], countryCodes: ["CA"], subdivisionCodes: ["CA-QC"] },
  { id: "ontario", bbox: [41, -96, 57, -74], countryCodes: ["CA"], subdivisionCodes: ["CA-ON"] }
];
const source = archive ? {
  ...readProject("address-sources.example.json").sources.find(s => s.id === "geonames-ca-full"),
  path: archive
} : {
  id: "city", name: "City", path: join(workspace, "source.csv.gz"), format: "delimited", header: false,
  delimiter: "\t", website: "https://example.test/", partition: { mode: "spatial" }, includeAddresses: true,
  mapping: { id: 0, houseNumber: 1, street: 2, city: 3, state: 4, country: 5, postcode: 6, lat: 7, lon: 8 }
};
const osmPath = join(workspace, "osm.jsonl.gz");
const size = 200_000;

function createFixture() {
  writeFileSync(join(workspace, "address-sources.json"), JSON.stringify({ sources: [source] }));
  writeFileSync(join(workspace, "regions.json"), JSON.stringify({ regions }));
  if (archive) {
    writeFileSync(osmPath, gzipSync('{"id":"osm/1","name":"Montréal"}\n'));
    return 1;
  }
  const rows = [];
  const docs = [];
  for (let i = 0; i < size; ++i) {
    const number = String(i % 190000 + 1);
    const street = "Rue " + (i % 500);
    const city = i % 10 === 0 ? "Ottawa" : "Montréal";
    const state = i % 10 === 0 ? "ON" : "QC";
    const code = "H" + (i % 9) + "A 0B" + (i % 8);
    rows.push([i, number, street, city, state, "CA", code, 45 + (i % 100) * 0.00021, -74.5].join("\t"));
    if (i % 83 === 0 && state === "QC") {
      docs.push(JSON.stringify({ id: "osm/" + i, house_number: number, street, city: "Montreal", state, country: "CA", lat: 45, lon: -74.5 }));
    }
  }
  writeFileSync(source.path, gzipSync(rows.join("\n") + "\n", { level: 1 }));
  writeFileSync(osmPath, gzipSync(docs.join("\n") + "\n", { level: 1 }));
  return docs.length;
}

async function sha(path) {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(path).pipe(createGunzip())) hash.update(chunk);
  return hash.digest("hex");
}

try {
  const osmDocs = createFixture();
  const adapter = {
    ...addressSourceAdapterOptions({ ...source, identity: { v: 1 } }, regions[0]),
    async *records() {
      // JS source chunks can split "é" in Montréal. Decode the byte stream
      // incrementally before passing it to the existing parser.
      const child = archive ? spawn("unzip", ["-p", source.path, source.archiveEntry]) : null;
      const status = child ? new Promise(done => {
        child.on("close", done);
        child.on("error", () => done(-1));
      }) : null;
      const input = (child?.stdout || createReadStream(source.path).pipe(createGunzip())).setEncoding("utf8");
      for await (const row of parseDelimitedRows(input, { delimiter: source.delimiter })) {
        const record = { ...source.defaults };
        for (const [key, index] of Object.entries(source.mapping)) record[key] = row[index];
        yield record;
      }
      if (child) assert.equal(await status, 0, "Unable to read CA_full.txt");
    }
  };
  const start = performance.now();
  const partition = await partitionAddressSourceSpatially(adapter, {
    regions, root: join(reference, "partitions"), normalizeRecord: normalizeExternalAddressRecord
  });
  const partitionMs = Math.round(performance.now() - start);
  const prepared = spatialPartitionForRegion({ ...source, identity: { v: 1 } }, partition, regions[0]);
  const sources = [createJsonlAddressSource(addressSourceAdapterOptions(prepared, regions[0]))];
  const outputPath = join(reference, "enriched.jsonl");
  const compressed = outputPath + ".gz";
  const actual = join(native, "enriched.jsonl.gz");
  for (const stage of ["cold", "replay"]) {
    const before = performance.now();
    rmSync(outputPath, { force: true });
    const { meta } = await augmentOsmWithAddressSources({
      root: reference, osmPath, outputPath, sources, osmDocs,
      candidateCache: { path: join(reference, "address-candidates.jsonl.gz") }
    });
    await pipeline(createReadStream(outputPath), createGzip({ level: 3 }), createWriteStream(compressed));
    const enrichmentMs = Math.round(performance.now() - before);
    const result = JSON.parse(execFileSync(binary, [workspace, native], { encoding: "utf8" }));
    assert.equal(result.meta.docs, meta.totalDocs);
    assert.equal(result.meta.osmDuplicates, meta.osmDuplicates);
    assert.equal(result.meta.candidateCache, meta.candidateCache);
    const digest = await sha(actual);
    assert.equal(digest, await sha(compressed));
    const bytes = file => statSync(file).size;
    const partitionBytes = folder => readdirSync(folder).filter(name => name.includes(".jsonl"))
      .reduce((total, name) => total + bytes(join(folder, name)), 0);
    const nativePartitions = join(native, "address-sources", source.id, "partitions");
    const counts = JSON.parse(readFileSync(join(nativePartitions, "partitions.meta.json"))).regions;
    assert.deepEqual(counts, partition.regions);
    console.log(JSON.stringify({
      stage, size: partition.rowsRead, docs: meta.totalDocs, digest,
      js: { partitionMs: stage === "cold" ? partitionMs : 0, enrichmentMs, bytes: bytes(compressed), partitionBytes: partitionBytes(partition.root) },
      rust: { partitionMs: result.partitionMs, enrichmentMs: result.enrichmentMs, bytes: bytes(actual), partitionBytes: partitionBytes(nativePartitions) }
    }));
  }
} finally {
  rmSync(workspace, { recursive: true, force: true });
}

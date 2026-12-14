// Verify the installed TypeScript/JavaScript package can read native output.
import assert from "node:assert/strict";
import {execFileSync} from "node:child_process";
import {createHash} from "node:crypto";
import {mkdtempSync, readFileSync, rmSync, writeFileSync} from "node:fs";
import {tmpdir} from "node:os";
import {join} from "node:path";
import {fileURLToPath} from "node:url";
import {gunzipSync} from "node:zlib";
import {buildResourceIndex, searchResourceIndex} from "rangefind/osm";

const binary = fileURLToPath(new URL("../target/release/osm-indexer", import.meta.url));
const kinds = ["pharmacy","family_doctor","specialist","hospital","clinic","lab","other"];
const rows = [46,45.5].flatMap((lat,i) => kinds.map(type => ({
  id: type + "/" + i, type, lat, lon: -73.5,
  name: "Établissement du Lac", aliases: ["Lake Health", "Lac"],
  details: {address: "12 rue d’Été, Montréal", sources: ["test/" + i]},
})));
const sha = bytes => createHash("sha256").update(bytes).digest("hex");
const base = mkdtempSync(join(tmpdir(),"health-compat-"));
try {
  const out = join(base,"output");
  writeFileSync(join(base,"release"),"test\n");
  const input = rows.map(row => JSON.stringify(row)).join("\n");
  writeFileSync(join(base,"inputs.json"),JSON.stringify({fixture:sha(input)}));
  execFileSync(binary,["health",base,out],{input,env:{PATH:"/no-executables"}});
  const manifest = JSON.parse(readFileSync(join(out,"manifest.json")));
  assert.deepEqual(Object.keys(manifest.partitions).sort(),[...kinds].sort());
  assert.equal(manifest.inputs.fixture,sha(input));
  for(const kind of kinds){
    const bytes = readFileSync(join(out,kind + ".json.gz"));
    assert.equal(sha(bytes),manifest.partitions[kind].sha256);
    const parsed = JSON.parse(gunzipSync(bytes));
    const reference = buildResourceIndex(kind,rows.filter(row => row.type === kind));
    assert.deepEqual(parsed,JSON.parse(JSON.stringify(reference)));
    const results = searchResourceIndex(parsed,"lake ete montreal",{lat:45.5,lon:-73.5,limit:1});
    assert.equal(results[0].id,kind + "/1");
    assert.deepEqual(results[0].details.sources,["test/1"]);
  }
  console.log("All seven native healthcare partitions match the published reader.");
} finally {
  rmSync(base,{recursive:true,force:true});
}

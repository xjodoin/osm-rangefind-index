import {test} from "node:test";
import assert from "node:assert/strict";
import {publishCanadaPlaces} from "../scripts/lib/canada_places.mjs";

const shards = Array.from({length:13}, (_,i) => ({id:String(i),groups:["canada"]}));
const root = {shards, built_at:"2026-12-01"};
const rows = shards.map(s => ["node/"+s.id, "City", s.id, 45, -73, "city", 1000, ""]);
rows.push(["qc/1", "Hospital", "0", 45, -73, "hospital", 0, "City"]);
const body = (changes={}) => Buffer.from(JSON.stringify({
  version:1, builtAt:root.built_at, hospitals:{date:"2026-12-07"}, rows, ...changes
}));
test("publishes full Canadian coverage with a conditional write",async () => {
  const calls = [];
  await publishCanadaPlaces({exists:async()=>false,putBytes:(...args)=>calls.push(args)},body(),root);
  assert.deepEqual(calls,[["canada/places-v1.json",body(),{ifNoneMatch:"*"}]]);
});
test("does not replace existing data on missing coverage, malformed rows or rollback",async () => {
  const store = {exists:async()=>true,getTextWithMetadata:async()=>({text:body({builtAt:"2026-12-02"}),etag:"v2"})};
  await assert.rejects(publishCanadaPlaces(store,body({rows:rows.slice(1)}),root),/coverage/);
  await assert.rejects(publishCanadaPlaces(store,body({rows:[...rows,["id","name","0",null,0]]}),root),/Invalid/);
  await assert.rejects(publishCanadaPlaces(store,body(),root),/newer/);
});

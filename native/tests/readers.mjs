// Test oracle only. The indexer binary has no JavaScript dependency.
import assert from 'node:assert/strict';
import {createNodeSearch} from 'rangefind/node';
import {searchOsmQuery} from 'rangefind/osm';
import {readFileSync} from 'node:fs';
import {join} from 'node:path';
const roots = process.argv.slice(2);
assert.equal(roots.length,2,"supply the two public/rangefind directories");
const manifests = roots.map(p=>JSON.parse(readFileSync(join(p,"manifest.min.json"))));
assert.equal(manifests[0].total,manifests[1].total);
assert.deepEqual(manifests[0].shards.map(s=>[s.id,s.total]),manifests[1].shards.map(s=>[s.id,s.total]));
const engines=await Promise.all(roots.map(source=>createNodeSearch({source})));
const probes=[
 ...['Monaco','Luxembourg','Monte-Carlo','Hotel de Paris','Stade Louis II','Kirchberg','Hôpital','pharmacie','Gare de Luxembourg','Grand Rue','Luxemburg','Café de Paris','moncoa','luxemborg'].map(q=>['osm',{q,limit:5}]),
 ...[[43.73,7.42],[49.61,6.12]].flatMap(([lat,lon])=>['restaurant','hotel','pharmacy','parking'].map(q=>['osm',{q,near:{lat,lon,radiusMeters:5000},limit:5}])),
 ...['monac','monte ca','luxemb','kirch','gare','caf'].map(q=>['suggest',{q,size:5}]),
 ['search',{q:'',size:5,sort:{field:'population',order:'desc'},facets:['category','type']}],
];
let failures=0;
for(const [op,request] of probes){
 const evaluate=async e=>{
  const r=op==='osm'?await searchOsmQuery(e,request):await e[op](request);
  if(op==='suggest')return r.suggestions.slice(0,5).map(v=>[v.text,v.weight,v.count,v.docShard]);
  return {total:r.total,results:r.results.slice(0,5).map(v=>v.id),...(op==='search'?{facets:r.facets}:{})};
 };
 const [a,b]=await Promise.all(engines.map(evaluate));
 try{assert.deepEqual(a,b)}catch{failures++;console.log(op,request.q,JSON.stringify(a).slice(0,165),JSON.stringify(b).slice(0,165))}
}
console.log(probes.length-failures,'of',probes.length,'matched');if(failures)process.exitCode=1;

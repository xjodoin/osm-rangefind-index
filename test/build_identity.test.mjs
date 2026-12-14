import assert from "node:assert/strict";
import test from "node:test";
import {
  advanceUnchangedBuild,
  planCorpusDelta,
  canCleanupPublishedBuild,
  buildContentFingerprint,
  buildShardFingerprint,
  previouslyBuiltBuilderVersion,
  previouslyBuiltContentFingerprint,
  selectRootCandidates,
  shouldReuseFrozenStats
} from "../scripts/lib/build_identity.mjs";

test("builder upgrades invalidate shards without invalidating unchanged routing content", () => {
  const content = buildContentFingerprint({
    entry: { extractIdentity: "pbf-v1", extractSchema: 9, docs: 42 },
    statsFingerprint: "100:200",
    overrides: { geoLeafSize: 256 }
  });
  assert.equal(
    buildShardFingerprint({ rangefindVersion: "0.3.15", contentFingerprint: content }),
    `rangefind@0.3.15:${content}`
  );
  assert.equal(
    buildShardFingerprint({
      rangefindVersion: "0.3.18",
      builderVersion: "0.3.16",
      contentFingerprint: content
    }),
    `rangefind@0.3.16:${content}`
  );
  assert.equal(
    previouslyBuiltContentFingerprint({ builtFingerprint: content }),
    content
  );
  assert.equal(
    previouslyBuiltBuilderVersion({ builtRangefindVersion: "0.3.16" }),
    "0.3.16"
  );
  assert.equal(
    previouslyBuiltBuilderVersion({
      builtRangefindVersion: "0.3.18",
      builtRangefindBuilderVersion: "0.3.16"
    }),
    "0.3.16"
  );
});

test("external address authority updates invalidate only affected shard content", () => {
  const base = {
    extractIdentity: "pbf-v1",
    extractSchema: 9,
    docs: 42
  };
  const before = buildContentFingerprint({
    entry: { ...base, enrichmentIdentity: "postal-v1" },
    statsFingerprint: "100:200"
  });
  const after = buildContentFingerprint({
    entry: { ...base, enrichmentIdentity: "postal-v2" },
    statsFingerprint: "100:200"
  });
  assert.notEqual(before, after);
});

test("region-scoped production publication retains the complete root", () => {
  const selected = [{ id: "quebec" }];
  const all = [{ id: "quebec" }, { id: "ontario" }];
  assert.equal(selectRootCandidates({
    selected,
    all,
    regionScoped: true,
    partial: false
  }), all);
  assert.equal(selectRootCandidates({
    selected,
    all,
    regionScoped: true,
    partial: true
  }), selected);
});

test("region-scoped production builds reuse planet scoring stats", () => {
  assert.equal(shouldReuseFrozenStats({ regionScoped: true, partial: false }), true);
  assert.equal(shouldReuseFrozenStats({ regionScoped: true, partial: true }), false);
  assert.equal(shouldReuseFrozenStats({ regionScoped: false, partial: false }), false);
});

test("a zero delta carries forward verified artifacts and schedules snapshot cleanup", () => {
  const entry = { builtFingerprint: "a", uploadedFingerprint: "a", termSetFingerprint: "a",
    suggestSetFingerprint: "older", cleaned: true };
  advanceUnchangedBuild(entry, "b");
  assert.deepEqual(entry, { builtFingerprint: "b", uploadedFingerprint: "b", termSetFingerprint: "b",
    suggestSetFingerprint: "older", cleaned: false });
  entry.uploadedFingerprint = "a";
  advanceUnchangedBuild(entry, "c");
  assert.equal(entry.uploadedFingerprint, "a");
});

test("cleanup never promotes an unbuilt, unpublished or newer pending corpus", () => {
  const entry = { builtFingerprint: "one", uploadedFingerprint: "one", cleaned: true };
  assert.equal(canCleanupPublishedBuild({}, undefined), false);
  assert.equal(canCleanupPublishedBuild(entry, "two"), false);
  assert.equal(canCleanupPublishedBuild({ ...entry, uploadedFingerprint: "old" }, "one"), false);
  advanceUnchangedBuild(entry, "two");
  assert.equal(canCleanupPublishedBuild(entry, "two"), true);
});

test("deletions alone rebuild the shard without encoding an empty posting list", () => {
  const entry = { docs: 500, deletedPending: 2 };
  const options = { maxDeltaRatio: 0.1, maxDeletedRatio: 0.1 };
  const plan = diff => planCorpusDelta({ added: 0, deleted: 0, changed: 0, deltaPath: "delta", ...diff }, entry, options);
  assert.deepEqual(plan({ deleted: 1 }), { update: false, reason: "deletion-only delta" });
  assert.equal(plan({}).noop, true);
  assert.deepEqual(plan({ changed: 1 }), { update: true, input: "delta", deletedPending: 2 });
});

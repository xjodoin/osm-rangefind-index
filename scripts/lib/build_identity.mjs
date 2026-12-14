export function buildContentFingerprint({ entry = {}, statsFingerprint, overrides = null }) {
  return `${entry.extractIdentity || "?"}:${entry.extractSchema || 0}:${entry.enrichmentIdentity || ""}:${entry.docs || 0}:${statsFingerprint}:${JSON.stringify(overrides)}`;
}

export function buildShardFingerprint({ rangefindVersion, builderVersion = rangefindVersion, contentFingerprint }) {
  return `rangefind@${builderVersion}:${contentFingerprint}`;
}

export function previouslyBuiltContentFingerprint(entry = {}) {
  // Before builder identity was tracked, builtFingerprint was exactly the
  // content fingerprint. Retaining it makes the state migration lossless.
  return entry.builtContentFingerprint || entry.builtFingerprint || "";
}

export function previouslyBuiltBuilderVersion(entry = {}) {
  return entry.builtRangefindBuilderVersion || entry.builtRangefindVersion || "";
}

export function selectRootCandidates({ selected, all, regionScoped, partial }) {
  return regionScoped && !partial ? all : selected;
}

export function shouldReuseFrozenStats({ regionScoped, partial }) {
  return regionScoped && !partial;
}

// A zero delta leaves every published byte unchanged. Carry forward only
// confirmations that belonged to that exact build, never a pending upload.
export function advanceUnchangedBuild(entry, fingerprint) {
  const prior = entry.builtFingerprint;
  if (!prior) throw new Error("Cannot advance an unbuilt shard");
  for (const key of ["uploadedFingerprint", "termSetFingerprint", "suggestSetFingerprint"]) {
    if (entry[key] === prior) entry[key] = fingerprint;
  }
  entry.builtFingerprint = fingerprint;
  entry.cleaned = false;
}

// A deferred upload can finish after another acquisition. Only its own
// matching corpus may replace the snapshot used as the next delta base.
export function canCleanupPublishedBuild(entry, currentFingerprint) {
  return Boolean(entry.builtFingerprint)
    && entry.builtFingerprint === entry.uploadedFingerprint
    && entry.builtFingerprint === currentFingerprint;
}

export function planCorpusDelta(diff, entry, options) {
  const full = reason => ({ update: false, reason });
  const docs = Math.max(1, entry.docs || diff.fresh);
  const deletedPending = (entry.deletedPending || 0) + diff.deleted;
  if (diff.added + diff.changed === 0) {
    // A deletion-only delta has no postings to encode. A full rebuild also
    // removes the obsolete rows instead of leaving them searchable.
    if (diff.deleted) return full("deletion-only delta");
    return { update: false, reason: "", noop: true };
  }
  if ((diff.added + diff.changed) / docs > options.maxDeltaRatio) return full("delta too large");
  if (deletedPending / docs > options.maxDeletedRatio) return full(`deletions pending ${deletedPending}`);
  return { update: true, input: diff.deltaPath, deletedPending };
}

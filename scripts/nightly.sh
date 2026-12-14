#!/usr/bin/env bash
# Cron entry point: low priority, single instance, env from .env.
# Usage: nightly.sh [update_index.mjs args...]
set -euo pipefail
cd "$(dirname "$0")/.."

[ -f .env ] && set -a && . ./.env && set +a
if [[ -z "${RANGEFIND_NATIVE_INDEXER:-}" && -f "$PWD/work/native/rangefind_indexer.node" && -f "$PWD/node_modules/rangefind/src/native_indexer.js" ]]; then
  export RANGEFIND_NATIVE_INDEXER="$PWD/work/native/rangefind_indexer.node"
fi
mkdir -p logs work
log_file="${INDEX_LOG_FILE:-logs/indexing.log}"
mkdir -p "$(dirname "$log_file")"
exec > >(tee -a "$log_file") 2>&1

# The weekend timer and manual service share this launcher. Hold one kernel
# lock across exec so a manual start cannot race the scheduled indexer.
exec 9>"${INDEX_LOCK_FILE:-work/.launcher.lock}"
if ! flock -n 9; then
  printf '[%s] launcher: another indexing process holds the lock; exiting\n' "$(date --iso-8601=seconds)"
  exit 0
fi

printf '[%s] launcher: starting %s\n' "$(date --iso-8601=seconds)" "$*"

if [[ -n "${RANGEFIND_NATIVE_INDEXER:-}" ]]; then
  node -e 'if (typeof require(process.env.RANGEFIND_NATIVE_INDEXER).corpusDelta !== "function") throw Error("Incompatible Rust indexer")'
  echo "launcher: Rust indexer loaded"
fi

if command -v ionice >/dev/null 2>&1; then
  exec nice -n 19 ionice -c 3 node scripts/update_index.mjs "$@"
fi

exec nice -n 19 node scripts/update_index.mjs "$@"

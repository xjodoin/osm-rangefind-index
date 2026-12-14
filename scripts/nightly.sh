#!/usr/bin/env bash
# Systemd entry point. The native process owns both shared locks.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ -f .env ]]; then
  set -a
  . ./.env
  set +a
fi
export ADDRESS_CANDIDATE_CACHE="${ADDRESS_CANDIDATE_CACHE:-0}"
binary="${OSM_INDEXER_BIN:-$PWD/work/native/osm-indexer}"
if [[ -z "${OSM_INDEXER_BIN:-}" && ! -e "$binary" ]]; then
  binary="$PWD/native/target/release/osm-indexer"
fi
if [[ ! -x "$binary" ]]; then
  echo "Missing $binary. Build with cargo build --release --locked --manifest-path native/Cargo.toml" >&2
  exit 1
fi
log_file="${INDEX_LOG_FILE:-logs/indexing.log}"
mkdir -p "$(dirname "$log_file")"
exec > >(tee -a "$log_file") 2>&1
if command -v ionice >/dev/null 2>&1; then
  exec nice -n 19 ionice -c 3 "$binary" "$@"
fi
exec nice -n 19 "$binary" "$@"

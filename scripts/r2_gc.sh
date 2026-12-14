#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export INDEX_LOG_FILE="${R2_GC_LOG_FILE:-logs/r2-gc.log}"
exec scripts/nightly.sh gc "$@"

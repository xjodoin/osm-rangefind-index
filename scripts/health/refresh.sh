#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
base="$PWD/work/health"
export PATH="$base/venv/bin:$PATH" PYTHONPATH="$PWD/scripts/health"
binary="${OSM_INDEXER_BIN:-$PWD/work/native/osm-indexer}"
[[ -x "$binary" ]] || { echo "Missing indexer at $binary" >&2; exit 1; }
exec 8>"$base/refresh.lock"
flock -n 8 || exit 0
stage=$(mktemp -d "$base/build.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
python scripts/health/download.py "$stage/inputs" latest
bash scripts/health/snapshot.sh "$PWD/work/regions" "$stage/osm"
python - "$stage" <<'PY'
import hashlib, json, sys
from pathlib import Path
from collect import REGIONS
stage = Path(sys.argv[1])
file = stage/"inputs/inputs.json"
checks = json.loads(file.read_bytes())
for region in REGIONS:
    path = stage/"osm"/(region+".gz")
    checks["osm/"+region] = hashlib.sha256(path.read_bytes()).hexdigest()
file.write_text(json.dumps(checks))
PY
python scripts/health/collect.py "$stage/inputs" "$stage/osm" |
  "$binary" health "$stage/inputs" "$stage/output"
# The installed native binary can predate source or attribution updates.
python scripts/health/metadata.py "$stage/inputs" "$stage/output"
python scripts/health/people.py "$stage/inputs" "$stage/output"
python scripts/health/activate.py "$stage/output" "$base/current"
# Only the publisher needs the R2 credentials.
if [[ -f .env ]]; then
  set -a
  source ./.env
  set +a
fi
python scripts/health/publish.py "$base/current"

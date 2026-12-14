#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../../.."
root="$PWD"
base="$root/work/health"
code="$root/scripts/health/us"
export PATH="$base/venv/bin:$PATH" PYTHONPATH="$root/scripts/health"
exec 8>"$base/us-refresh.lock"
flock -n 8 || exit 0
stage=$(mktemp -d "$base/us.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
cd "$stage"
mkdir stage
python "$code/download.py"
python "$code/sources.py" npi
python "$code/network.py"
python "$code/sources.py" osm
python "$code/address.py" clinicians
python "$code/address.py" addresses
python "$code/join.py" prepare match
python "$code/build.py"
(
    set -a
    source "$root/.env"
    set +a
    python "$code/publish_us.py"
)

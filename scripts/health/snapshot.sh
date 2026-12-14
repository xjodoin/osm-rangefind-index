#!/usr/bin/env bash
# Read only finalized exports. Refuse a release if any file changes during the scan.
set -euo pipefail
root=$1
output=$2
mkdir "$output"
export root output LC_ALL=C
mapfile -t regions < <(python -c 'from collect import REGIONS; print(*REGIONS,sep="\n")')
[[ ${#regions[@]} == 13 ]]
paths=()
for region in "${regions[@]}"; do
  paths+=("$root/$region/data/osm-enriched-places.jsonl.gz")
done
stat -c '%i %s %y %n' "${paths[@]}" >"$output/before"
printf '%s\n' "${regions[@]}" | xargs -P2 -n1 bash -euo pipefail -c '
  gzip -dc "$root/$0/data/osm-enriched-places.jsonl.gz" |
    grep -E "\"category\":\"(amenity|healthcare)\"|\"type\":\"(optician|pharmacy)\"" |
    gzip -1 > "$output/$0.gz"
'
stat -c '%i %s %y %n' "${paths[@]}" | cmp - "$output/before"

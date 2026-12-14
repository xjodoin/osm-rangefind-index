"""Validate a complete directory before switching readers to it."""

import gzip
import hashlib
import json
import re
from pathlib import Path
import shutil
import sys
import uuid

MINIMUM = dict(
    pharmacy=12000,
    clinic=7000,
    hospital=2200,
    other=20000,
    lab=1200,
    specialist=500,
    family_doctor=1000,
)


def validate(folder, previous=None):
    manifest = json.loads((folder / "manifest.json").read_bytes())
    if manifest["version"] != 1 or set(manifest["partitions"]) != set(MINIMUM):
        raise ValueError("Unsupported or incomplete release")
    if not manifest["license"] or not manifest["attribution"] or not manifest["inputs"]:
        raise ValueError("Missing provenance")
    if previous:
        old = json.loads((previous / "manifest.json").read_bytes())
        if manifest["built"] <= old["built"]:
            raise ValueError("Refusing stale release")
    for kind, minimum in MINIMUM.items():
        data = (folder / f"{kind}.json.gz").read_bytes()
        meta = manifest["partitions"][kind]
        if hashlib.sha256(data).hexdigest() != meta["sha256"]:
            raise ValueError(f"Invalid checksum for {kind}")
        index = json.loads(gzip.decompress(data))
        if previous:
            minimum = max(minimum, old["partitions"][kind]["count"] * 0.85)
        if (
            index["version"] != 1
            or index["type"] != kind
            or not index["postings"]
            or len(index["rows"]) != meta["count"]
            or meta["count"] < minimum
        ):
            raise ValueError(f"Invalid or reduced coverage for {kind}")
    return manifest


def activate(folder, current):
    previous = current.resolve() if current.exists() else None
    manifest = validate(folder, previous)
    releases = current.parent.resolve() / "releases"
    releases.mkdir(exist_ok=True)
    target = releases / ("health-" + uuid.uuid4().hex)
    folder.rename(target)
    link = current.parent / (".next-" + target.name)
    link.symlink_to(target.relative_to(current.parent.resolve()))
    link.replace(current)
    print("Activated", manifest["built"], manifest["overture"], target.name, flush=True)
    for path in releases.iterdir():
        if (
            path not in (target, previous)
            and re.fullmatch(r"health-[0-9a-f]{32}", path.name)
            and not path.is_symlink()
        ):
            shutil.rmtree(path)


if __name__ == "__main__":
    activate(Path(sys.argv[1]).absolute(), Path(sys.argv[2]).absolute())

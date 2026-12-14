"""Use current source notices even with an older v1 encoder on the host."""

import hashlib
import json
from pathlib import Path
import sys


def update(inputs, output):
    path = output / "manifest.json"
    manifest = json.loads(path.read_text())
    manifest["attribution"] = Path(__file__).with_name("NOTICE.md").read_text()
    manifest["nppes"] = (inputs / "nppes-release").read_text().strip()
    manifest["inputs"]["professions.psv"] = hashlib.sha256(
        Path(__file__).with_name("professions.psv").read_bytes()
    ).hexdigest()
    path.write_text(json.dumps(manifest, ensure_ascii=False))


if __name__ == "__main__":
    update(Path(sys.argv[1]), Path(sys.argv[2]))

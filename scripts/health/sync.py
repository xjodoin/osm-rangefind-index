"""Pull the current private directory over SSH into a TakeCare data mount."""

from pathlib import Path
from tempfile import TemporaryDirectory
import fcntl
import json
import shutil
import subprocess
import sys

import activate


def sync(remote, mount):
    mount.mkdir(parents=True, exist_ok=True)
    current = mount / "current"
    names = [kind + ".json.gz" for kind in activate.MINIMUM] + ["manifest.json"]
    with (mount / ".sync.lock").open("a") as lock, TemporaryDirectory(dir=mount) as tmp:
        fcntl.flock(lock, fcntl.LOCK_EX)
        stage = Path(tmp) / "candidate"
        stage.mkdir()

        def copy(files):
            subprocess.run(
                [
                    "scp",
                    "-q",
                    "-4",
                    "-o",
                    "BatchMode=yes",
                    "-o",
                    "ConnectTimeout=15",
                    *[remote.rstrip("/") + "/" + name for name in files],
                    str(stage),
                ],
                check=True,
                timeout=300,
            )

        copy(["manifest.json"])
        manifest = (stage / "manifest.json").read_bytes()
        if not current.exists() or manifest != (current / "manifest.json").read_bytes():
            copy(names[:-1])
            activate.activate(stage, current)
        # Expose stable file names to older readers. Preserve any pre-existing
        # snapshot before migrating regular files to links on the first run.
        backup = mount / "before-sync"
        for name in names:
            path = mount / name
            if path.is_symlink() and path.readlink() == Path("current") / name:
                continue
            if path.exists():
                backup.mkdir(exist_ok=True)
                if not (backup / name).exists():
                    shutil.copy2(path, backup / name)
            link = Path(tmp) / name
            link.symlink_to(Path("current") / name)
            link.replace(path)
        print("Current", json.loads(manifest)["built"])


if __name__ == "__main__":
    sync(sys.argv[1], Path(sys.argv[2]).absolute())

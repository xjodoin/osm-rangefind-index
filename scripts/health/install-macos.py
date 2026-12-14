"""Install a per-user sync job for an existing local TakeCare directory."""
import os
import plistlib
from pathlib import Path
import shutil
import subprocess
import sys

label = "dev.rangefind.health-sync"
remote, path = sys.argv[1:]
mount = Path(path).resolve(strict=True)
home = Path.home()
base = home / "Library/Application Support/Rangefind"
base.mkdir(parents=True, exist_ok=True)
for name in ["activate.py", "sync.py"]:
    shutil.copy2(Path(__file__).with_name(name), base / name)
plist = home / "Library/LaunchAgents" / (label + ".plist")
plist.parent.mkdir(parents=True, exist_ok=True)
log = str(home / "Library/Logs" / (label + ".log"))
job = dict(
    Label=label,
    ProgramArguments=["/usr/bin/python3", str(base / "sync.py"), remote, str(mount)],
    WorkingDirectory=str(mount),
    StandardErrorPath=log,
    StandardOutPath=log,
    RunAtLoad=True,
    StartInterval=21600,
)
domain = f"gui/{os.getuid()}"
if plist.exists():
    subprocess.run(["launchctl", "bootout", domain, str(plist)], check=False)
plist.write_bytes(plistlib.dumps(job))
subprocess.run(["launchctl", "bootstrap", domain, str(plist)], check=True)

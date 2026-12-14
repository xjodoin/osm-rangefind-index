"""Cache the DOT release by blob ID. The NAD ZIP uses Deflate64."""

from pathlib import Path
import requests, os, re, subprocess

URL = "https://data.transportation.gov"
ASSET = "fc2s-wawr"


def main():
    response = requests.get(f"{URL}/api/views/{ASSET}", timeout=60)
    response.raise_for_status()
    meta = response.json()
    blob = meta["blobId"]
    if not re.fullmatch("[0-9a-f-]{36}", blob):
        raise ValueError("Unexpected NAD ID")
    path = Path("../nad.zip")
    stamp = Path("../nad.release")
    if not (
        stamp.exists()
        and stamp.read_text() == blob
        and path.exists()
        and path.stat().st_size == meta["blobFileSize"]
    ):
        with requests.get(
            f"{URL}/download/{ASSET}/application%2Fx-zip-compressed", stream=True, timeout=180
        ) as r, open("nad.part", "wb") as f:
            r.raise_for_status()
            for part in r.iter_content(1024 * 1024):
                f.write(part)
        if Path("nad.part").stat().st_size != meta["blobFileSize"]:
            raise ValueError("Truncated NAD")
        subprocess.run(["unzip", "-tq", "nad.part"], check=True)
        os.replace("nad.part", path)
        stamp.write_text(blob)
    Path("nad-release").write_text(blob)


if __name__ == "__main__":
    main()

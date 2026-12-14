"""Stream the monthly CMS network archives. Only retain retail NPI and ZIP."""

import subprocess, zipfile, shutil, tempfile
from pathlib import Path


def network():
    retail = set()
    with zipfile.ZipFile("inputs/network.zip") as outer:
        for name in outer.namelist():
            if not name.lower().startswith("pharmacy networks file") or not name.endswith(
                ".zip"
            ):
                continue
            with tempfile.NamedTemporaryFile(dir="stage") as temp, outer.open(name) as member:
                shutil.copyfileobj(member, temp, 1024 * 1024)
                temp.flush()
                with zipfile.ZipFile(temp.name) as z:
                    if len(z.namelist()) != 1:
                        raise ValueError("Unexpected Part D layout")
                    header = z.open(z.namelist()[0]).readline().decode().strip().split("|")
                    if (
                        header[3:5] != ["PHARMACY_NUMBER", "PHARMACY_ZIPCODE"]
                        or header[7] != "PHARMACY_RETAIL"
                    ):
                        raise ValueError("Unexpected retail network columns")
                # CMS pads a 10-digit NPI with 10. Do not retain any plan or price data.
                cmd = """unzip -p "$1" | LC_ALL=C awk -F'|' 'length($4)==12 && substr($4,1,2)=="10" && $8=="Y" {seen[substr($4,3) "," $5]=1} END {for (i in seen) print i}'"""
                output = subprocess.check_output(
                    ["bash", "-o", "pipefail", "-c", cmd, "network", temp.name], text=True
                )
                retail.update(output.splitlines())
                print(name, len(retail), flush=True)
    if len(retail) < 40000:
        raise ValueError("Incomplete network")
    Path("stage/retail.csv").write_text("npi,zip\n" + "\n".join(sorted(retail)) + "\n")


if __name__ == "__main__":
    network()

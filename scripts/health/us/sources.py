"""Prepare public US business locations. Never extract mailing addresses or personal contacts."""

from pathlib import Path
import csv, re, sys, zipfile, subprocess
import duckdb

STATES = dict(
    zip(
        "AL AK AZ AR CA CO CT DE DC FL GA HI ID IL IN IA KS KY LA ME MD MA MI MN MS MO MT NE NV NH NJ NM NY NC ND OH OK OR PA RI SC SD TN TX UT VT VA WA WV WI WY PR".split(),
        "alabama alaska arizona arkansas california colorado connecticut delaware district-of-columbia florida us-georgia hawaii idaho illinois indiana iowa kansas kentucky louisiana maine maryland massachusetts michigan minnesota mississippi missouri montana nebraska nevada new-hampshire new-jersey new-mexico new-york north-carolina north-dakota ohio oklahoma oregon pennsylvania rhode-island south-carolina south-dakota tennessee texas utah vermont virginia washington west-virginia wisconsin wyoming puerto-rico".split(),
        strict=True,
    )
)


def connect():
    return duckdb.connect(
        config={"threads": 2, "memory_limit": "2300MB", "preserve_insertion_order": False}
    )


def npi():
    with zipfile.ZipFile("inputs/nppes.zip") as f:
        path = next(k for k in f.namelist() if re.fullmatch(r"npidata_pfile_[0-9-]+\.csv", k))
        with f.open(path) as source, open("stage/npi.csv", "w") as dest:
            w = csv.writer(dest)
            w.writerow(
                [
                    "npi",
                    "entity",
                    "org",
                    "surname",
                    "given",
                    "credential",
                    "alias",
                    "street",
                    "suite",
                    "city",
                    "state",
                    "zip",
                    "phone",
                ]
            )
            header = next(csv.reader([source.readline().decode("utf-8-sig")]))
            if (
                header[39] != "NPI Deactivation Date"
                or header[28] != "Provider First Line Business Practice Location Address"
            ):
                raise ValueError("Unexpected NPPES format")
            for line in source:
                head = line.split(b'","', 42)
                if (
                    len(head) != 43
                    or head[39]
                    or head[33] != b"US"
                    or head[1] not in (b"1", b"2")
                ):
                    continue
                r = next(
                    csv.reader([(b'","'.join(head[:42]) + b'"').decode("utf8", "replace")])
                )
                if (
                    len(r) == 42
                    and r[31] in STATES
                    and r[28]
                    and re.fullmatch("[0-9]{5}", r[32][:5])
                ):
                    w.writerow(
                        [
                            r[0],
                            r[1],
                            r[4],
                            r[5],
                            r[6],
                            r[10],
                            r[11] if r[12] == "3" else "",
                            r[28],
                            r[29],
                            r[30],
                            r[31],
                            r[32][:5],
                            r[34],
                        ]
                    )
    db = connect()
    db.execute(
        "copy (select * from read_csv('stage/npi.csv',all_varchar=true,header=true)) to 'stage/npi.parquet' (format parquet)"
    )
    print(db.execute("select entity,count(*) from 'stage/npi.parquet' group by 1").fetchall())


def osm():
    for st, region in STATES.items():
        src = Path("../../regions") / region / "data/osm-enriched-places.jsonl.gz"
        if not src.exists():
            print("Missing OSM", region, flush=True)
            continue
        before = src.stat()
        dst = Path("stage") / (st + ".osm")
        with dst.open("wb") as out:
            subprocess.run(
                [
                    "bash",
                    "-o",
                    "pipefail",
                    "-c",
                    """gzip -dc "$1" | LC_ALL=C grep -E '"category":"healthcare"|"type":"(pharmacy|hospital|doctors|dentist|clinic|laboratory|optician)"'""",
                    "osm",
                    str(src),
                ],
                stdout=out,
                check=True,
            )
        if (src.stat().st_ino, src.stat().st_mtime_ns) != (before.st_ino, before.st_mtime_ns):
            raise ValueError("OSM changed during read")
        print(st, dst.stat().st_size, flush=True)


if __name__ == "__main__":
    {"npi": npi, "osm": osm}[sys.argv[1]]()

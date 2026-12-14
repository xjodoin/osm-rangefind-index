"""Batch public practice addresses only. IDs are local to the batch."""

import csv, io, time, requests, sqlite3, json
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

URL = "https://geocoding.geo.census.gov/geocoder/locations/addressbatch"


def batch(rows):
    buf = io.StringIO()
    csv.writer(buf).writerows((i, *r) for i, r in enumerate(rows))
    for retry in range(4):
        try:
            response = requests.post(
                URL,
                files={"addressFile": ("addresses.csv", buf.getvalue())},
                data={"benchmark": "Public_AR_Current"},
                timeout=(20, 600),
            )
            response.raise_for_status()
            data = list(csv.reader(io.StringIO(response.content.decode("utf-8-sig"))))
            if sorted(int(r[0]) for r in data) != list(range(len(rows))):
                raise ValueError("Incomplete Census batch")
            return [(rows[int(r[0])], r[2:6]) for r in data]
        except (requests.RequestException, ValueError, IndexError):
            if retry == 3:
                raise
            time.sleep(15 * 2**retry)


def main():
    db = sqlite3.connect("../census.sqlite", timeout=180)
    db.execute(
        "create table if not exists matches(site text primary key,result text,ts integer)"
    )

    known = set(
        r[0]
        for r in db.execute("select site from matches where ts>?", (time.time() - 90 * 86400,))
    )
    for path in Path(".").glob("points-*.csv"):
        with path.open() as f:
            known.update(json.dumps(r[:4]) for r in csv.reader(f))
    rows = [
        r[:4]
        for r in csv.reader(open("targets.csv"))
        if json.dumps(r[:4]) not in known and r[2] != "PR" and len(r[0]) < 100
    ]
    with ThreadPoolExecutor(max_workers=2) as pool:
        for i, res in enumerate(
            pool.map(batch, (rows[j : j + 9500] for j in range(0, len(rows), 9500)))
        ):
            with db:
                db.executemany(
                    "insert or replace into matches values (?,?,?)",
                    [(json.dumps(k), json.dumps(v), int(time.time())) for k, v in res],
                )
            print(i, len(rows), sum(v[:2] == ["Match", "Exact"] for k, v in res), flush=True)


if __name__ == "__main__":
    main()

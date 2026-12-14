from pathlib import Path
from tempfile import TemporaryDirectory
from contextlib import chdir
import csv, unittest, zipfile

import build
from join import match
from sources import connect, npi, STATES
from publish_us import verify


class USDirectoryTests(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.enterContext(chdir(tmp.name))
        for p in ("inputs", "stage", "output"):
            Path(p).mkdir()

    def test_nppes_retains_business_fields_and_active_ids_only(self):
        fields = ["field" + str(i) for i in range(44)]
        fields[28] = "Provider First Line Business Practice Location Address"
        fields[39] = "NPI Deactivation Date"
        with open("npi.csv", "w") as f:
            w = csv.writer(f, quoting=csv.QUOTE_ALL)
            w.writerow(fields)
            for i in range(3):
                r = [""] * 44
                r[0:2] = [str(i), "1"]
                r[20] = "Not a practice"
                r[28:34] = [
                    "1 Test Street",
                    "",
                    "BOSTON",
                    "MA",
                    "021141234",
                    "CA" if i == 2 else "US",
                ]
                if i == 1:
                    r[39] = "2020-01-01"
                w.writerow(r)
        with zipfile.ZipFile("inputs/nppes.zip", "w") as f:
            f.write("npi.csv", "npidata_pfile_1-2.csv")
        npi()
        self.assertNotIn("Not a practice", Path("stage/npi.csv").read_text())
        self.assertEqual(
            connect().execute("select npi,zip from 'stage/npi.parquet'").fetchall(),
            [("0", "02114")],
        )

    def test_zip_precedence_conflicts_and_suite_normalization(self):
        db = connect()
        db.execute(
            """create table people as select 'MA' state,'BOSTON' city,'02114' zip,'2 MAIN ST STE 7' street,'1' entity"""
        )
        for base in ["active", "additional", "npi"]:
            db.execute(f"copy people to 'stage/{base}.parquet' (format parquet)")
        Path("inputs/xubh-q36u.csv").write_text(
            "City/Town,ZIP Code,Address,State\nBOSTON,02114,3 OTHER RD,MA\n"
        )
        db.execute(
            """copy (select * from (values ('BOSTON','02114','2 MAIN STREET',42.3,-71.1),('BOSTON','','2 MAIN ST',42.9,-71.7),('BOSTON','02114','3 OTHER RD',42.9,-71.1),('BOSTON','02114','3 OTHER RD',42.3,-71.1)) t(city,zip,street,lat,lon)) to 'stage/MA.parquet' (format parquet)"""
        )
        match("MA")
        self.assertEqual(
            db.execute(
                "select street,quality from read_parquet('stage/MA.locations')"
            ).fetchall(),
            [("2 MAIN ST STE 7", 1)],
        )

    def test_sources_and_types(self):
        self.assertEqual(len(STATES), 52)
        self.assertEqual(build.typename(build.cmscode("FAMILY PRACTICE")), "family_doctor")
        self.assertEqual(build.cmscode("CARDIOVASCULAR DISEASE (CARDIOLOGY)"), "cardiology")
        self.assertEqual(build.orgcode("Example Clinical Laboratory"), "laboratory")
        self.assertIsNone(build.orgcode("Collaboration"))
        self.assertEqual(build.phone("+1 212-555-0101"), "2125550101")

    def test_address_normalization(self):
        from geo import key

        self.assertEqual(
            key("45-12 North Main Street Suite 8, Boston, MA 02114"),
            ("45-12 N MAIN ST", "BOSTON", "MA", "02114"),
        )
        self.assertIsNone(key("PO BOX 29, Boston, MA 02114"))
        self.assertIsNone(key("91, Boston, MA 02114"))

    def test_census_ranges(self):
        from overlay import estimate

        site = ("3 MAIN ST", "BOSTON", "MA", "02114")
        places = {"02114": ("MA", 42.36, -71.06)}
        result = ["Match", "Exact", "3 MAIN ST, BOSTON, MA, 02114", "-71.064,42.361"]
        self.assertEqual(estimate(site, result, places), (42.361, -71.064, 7))
        for bad in [
            ["Tie"],
            ["No_Match"],
            [*result[:3], "-100,43"],
            ["Match", "Non_Exact", "3 MAINE ST, BOSTON, MA, 02114", result[3]],
            ["Match", "Exact", "4 MAIN ST, BOSTON, MA, 02114", result[3]],
        ]:
            self.assertIsNone(estimate(site, bad, places))

    def test_conflicting_points_and_estimates(self):
        import json, sqlite3
        from unittest.mock import patch
        import overlay

        site = ("3 MAIN ST", "BOSTON", "MA", "02114")
        for name in (
            "shared",
            "points-5",
            "points-4",
            "points-0",
            "points-6",
            "locality",
            "campus",
        ):
            Path(name + ".csv").touch()
        with open("points-4.csv", "w") as f:
            csv.writer(f).writerow((*site, 42.36, -71.06, 4))
        with sqlite3.connect("test.sqlite") as db:
            db.execute("create table matches(site,result,ts)")
            db.execute(
                "insert into matches values(?,?,unixepoch())",
                (
                    json.dumps(site),
                    json.dumps(
                        ["Match", "Exact", "3 MAIN ST, BOSTON, MA, 02114", "-71.061,42.361"]
                    ),
                ),
            )
        with patch.object(overlay, "postcode_index", return_value={}), patch.object(
            overlay.sqlite3, "connect", return_value=db
        ):
            self.assertEqual(overlay.resolve()[site], (42.36, -71.06, 4))
            with open("points-5.csv", "w") as f:
                csv.writer(f).writerow((*site, 42.39, -71.06, 5))
            self.assertNotIn(site, overlay.resolve())
        db.close()

    def test_reject_bad_publication(self):
        row = [
            "cms",
            "ref",
            "specialist",
            "cardiology",
            "Test",
            "Example",
            None,
            None,
            None,
            None,
            None,
            "02114",
        ]
        digest = build.put([row])
        route = build.put(
            dict(
                areas={digest: 1},
                routes=[["02114", "Boston", "MA", 42, -71, [digest]]],
                vocabulary=build.VOCAB,
            )
        )
        meta = dict(
            country="US",
            version=1,
            routing=route,
            attribution="Test",
            counts={"records": 1},
            kinds={"specialist": 1},
        )
        self.assertEqual(verify(Path("output"), meta), [digest, route])
        Path("output", digest + ".json.gz").write_bytes(b"broken")
        with self.assertRaises(ValueError):
            verify(Path("output"), meta)

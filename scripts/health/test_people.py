import json
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from people import investigator, records


class PublicRoleTests(unittest.TestCase):
    def test_clinical_credential_is_explicit(self):
        self.assertIsNone(investigator("Dr. Alex Test, PhD"))
        self.assertIsNone(investigator("Study Director, MD"))
        self.assertEqual(investigator("Dre Ana Lévy, M.D."), ("Ana Lévy", "md"))

    def setUp(self):
        root = TemporaryDirectory()
        self.addCleanup(root.cleanup)
        self.folder = Path(root.name)
        for name in ("examiners", "trials"):
            (self.folder / (name + ".ndjson")).touch()
        self.site = dict(
            id="on:1",
            name="Example Hospital",
            key="example hospital",
            lat=43,
            lon=-79,
            details={"address": "55 Maple Road, Toronto, ON, M5G1X8"},
        )
        self.data = {"hospital": {"rows": [self.site]}}

    def test_examiners_need_civic_street_and_postal_match(self):
        entries = [
            ["123", "*Test, Ana (MH)", address, "Toronto", "Ontario", pc]
            for address, pc in [
                ("55 Maple Rd", "M5G 1X8"),
                ("54 Maple Rd", "M5G1X8"),
                ("55 Bay Rd", "M5G1X8"),
                ("55 Maple Rd", "M5G1X9"),
            ]
        ]
        (self.folder / "examiners.ndjson").write_text(
            "".join(json.dumps(e) + "\n" for e in entries)
        )
        rows = list(records(self.data, self.folder))
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0][:2], ("tc:123", "Ana Test"))

    def test_trials_match_site_and_collapse_repeat_studies(self):
        entries = [
            ["NCT" + str(i), "2026-01-05", "Ana Test, MD", site, city, "Ontario", pc]
            for i, (site, city, pc) in enumerate(
                [("Example Hospital", "Toronto", "M5G1X8")] * 2
                + [
                    ("Other Hospital", "Toronto", "M5G1X8"),
                    ("Example Hospital", "Toronto", "M5G1X9"),
                    ("Example Hospital", "Hamilton", "M5G1X8"),
                ]
            )
        ]
        (self.folder / "trials.ndjson").write_text(
            "".join(json.dumps(e) + "\n" for e in entries)
        )
        rows = list(records(self.data, self.folder))
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0][-1], ["ct:NCT0", "ct:NCT1"])
        self.data["hospital"]["rows"].append(dict(self.site, id="on:2", lat=46))
        self.assertFalse(list(records(self.data, self.folder)))

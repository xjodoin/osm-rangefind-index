import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from collect import Directory, norm
from professions import TERMS, classify
from registry import practices


class ProfessionTests(unittest.TestCase):
    def test_profession_and_specialty_are_searchable_in_both_languages(self):
        for key, (en, fr, _) in TERMS.items():
            with self.subTest(key=key):
                d = Directory()
                d.add("other", "test", "Centre", 45, -73, "Main Street", professional=key)
                row = d.rows["test"]
                self.assertEqual(row["details"]["discipline"], {"en": en, "fr": fr})
                self.assertIn(en, row["aliases"])
                self.assertIn(fr, row["aliases"])

    def test_service_does_not_imply_registration(self):
        self.assertEqual(classify("nutrition centre", "nutrition_service"), "nutrition_service")
        self.assertEqual(classify("registered dietitian", "nutrition_service"), "dietitian")
        self.assertEqual(classify("infirmiere praticienne", "nursing"), "nurse_practitioner")
        self.assertEqual(classify("cardiologist", "doctors_office"), "cardiology")
        self.assertEqual(classify("psychologue", "health_care"), "psychology")
        self.assertIsNone(classify("health centre", "health_care"))

    def test_only_match_known_care_sites_without_inheriting_reception_contacts(self):
        d = Directory()
        d.add(
            "clinic",
            "clinic:1",
            "Example",
            45,
            -73,
            "25 Bay Street, Toronto, ON, M5J 2N8",
            phone="4165550123",
        )
        with TemporaryDirectory() as tmp:
            rows = [
                ["001", "Alex", "Doe", "MD", "25 Bay St", "M5J2N8", "Toronto", "ON"],
                ["002", "Pat", "Doe", "MD", "25 King St", "M5J2N8", "Toronto", "ON"],
                ["003", "Alex", "Test", "MD", "15 Bay St", "M5J2N8", "Toronto", "ON"],
                ["004", "Jane", "Test", "MD", "25 Bay St", "M5J2N7", "Toronto", "ON"],
            ]
            (Path(tmp) / "canadian-practices.ndjson").write_text(
                "".join(json.dumps(x) + "\n" for x in rows)
            )
            practices(d, Path(tmp), norm)
        self.assertEqual(list(d.rows), ["clinic:1", "nppes:001"])
        details = d.rows["nppes:001"]["details"]
        self.assertEqual(details["listing"], "practitioner")
        self.assertNotIn("phone", details)

    def test_exclude_mistagged_parking_and_animal_care(self):
        d = Directory()
        for name in ("Stationnement Indigo Laval", "Animal Hospital", "Clinique vétérinaire"):
            d.add("other", "ov:1", name, 45, -73, "Main Street", professional="dentist")
        self.assertFalse(d.rows)

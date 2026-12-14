import unittest
from collect import Directory


class DirectoryTest(unittest.TestCase):
    def test_branch_merge_and_contact_precedence(self):
        d = Directory()
        d.add(
            "pharmacy", "bc:1", "Example Pharmacy", 49, -123, "12 Main St", phone="6045550123"
        )
        d.add("pharmacy", "osm:1", "Example", 49, -123, "12 Main St", hours="24/7")
        d.add("pharmacy", "osm:2", "Example", 49.1, -123, "80 Main St")
        d.add("pharmacy", "ov:3", "Example", 49, -123, "12 Main St", phone="6045550124")
        self.assertEqual(len(d.rows), 3)
        details = d.rows["bc:1"]["details"]
        self.assertEqual(details["phone"], "+16045550123")
        self.assertEqual(details["sources"], ["bc:1", "osm:1"])
        self.assertEqual(details["opening_hours"], "24/7")

    def test_shared_reception_does_not_merge_providers(self):
        d = Directory()
        for ref, name in [("ov:1", "Example Cardiology"), ("ov:2", "Example Neurology")]:
            d.add("specialist", ref, name, 49, -123, "12 Main St", phone="6045550123")
        self.assertEqual(len(d.rows), 2)

    def test_reject_non_sites_and_unsafe_urls(self):
        d = Directory()
        d.add("hospital", "ov:1", "Hospital Foundation", 49, -123, "Main")
        d.add("hospital", "osm:2", "Hospital", 49, -123, "Main", website="javascript:alert(1)")
        self.assertEqual(list(d.rows), ["osm:2"])
        self.assertNotIn("website", d.rows["osm:2"]["details"])

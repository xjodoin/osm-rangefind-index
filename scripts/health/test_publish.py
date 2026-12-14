import hashlib
from io import BytesIO
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, patch

from publish import publish


class PublishTests(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.folder = Path(tmp.name)
        self.payload = b"public"
        self.digest = hashlib.sha256(self.payload).hexdigest()
        self.manifest = {
            "built": "2026-12-14",
            "partitions": {"clinic": {"sha256": self.digest}},
        }
        (self.folder / "manifest.json").write_text(json.dumps(self.manifest))
        (self.folder / "clinic.json.gz").write_bytes(self.payload)
        check = patch("publish.validate", return_value=self.manifest)
        check.start()
        self.addCleanup(check.stop)
        self.client = Mock()
        self.client.exceptions.NoSuchKey = FileNotFoundError

    def test_immutable_partition_then_conditional_manifest(self):
        self.client.get_object.side_effect = [
            {"Body": BytesIO(b'{"built":"2026-12-01"}'), "ETag": "old"},
            {"Body": BytesIO(self.payload)},
        ]
        publish(self.folder, self.client, "bucket", "root/")
        part, root = self.client.put_object.call_args_list
        self.assertEqual(part.kwargs["Key"], "root/canada/health/" + self.digest + ".json.gz")
        self.assertEqual(root.kwargs["Key"], "root/canada/health/manifest.json")
        self.assertEqual(root.kwargs["IfMatch"], "old")

    def test_bad_readback_leaves_manifest_untouched(self):
        self.client.get_object.side_effect = [FileNotFoundError(), {"Body": BytesIO(b"broken")}]
        with self.assertRaisesRegex(ValueError, "verification"):
            publish(self.folder, self.client, "bucket")
        self.assertEqual(self.client.put_object.call_count, 1)

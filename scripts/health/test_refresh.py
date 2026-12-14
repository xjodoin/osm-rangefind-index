import gzip
import hashlib
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import activate
from sync import sync
from download import latest_release


class RefreshTests(unittest.TestCase):
    def setUp(self):
        self.tmp = TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.current = self.root / "current"
        floors = patch.object(activate, "MINIMUM", {"lab": 1})
        floors.start()
        self.addCleanup(floors.stop)

    def release(self, day, size=10):
        folder = self.root / "stage"
        folder.mkdir()
        payload = gzip.compress(
            json.dumps(
                dict(version=1, type="lab", postings={"lab": [0]}, rows=[{}] * size)
            ).encode()
        )
        (folder / "lab.json.gz").write_bytes(payload)
        manifest = dict(
            version=1,
            built=day,
            overture="2026-11-18.0",
            attribution="notice",
            license="license",
            inputs={"a": "hash"},
            partitions={"lab": dict(count=size, sha256=hashlib.sha256(payload).hexdigest())},
        )
        (folder / "manifest.json").write_text(json.dumps(manifest))
        return folder

    def test_corruption_cannot_replace_current(self):
        activate.activate(self.release("01"), self.current)
        old = self.current.resolve()
        folder = self.release("02")
        (folder / "lab.json.gz").write_bytes(b"broken")
        with self.assertRaisesRegex(ValueError, "checksum"):
            activate.activate(folder, self.current)
        self.assertEqual(old, self.current.resolve())

    def test_declines_coverage_loss(self):
        activate.activate(self.release("01"), self.current)
        with self.assertRaisesRegex(ValueError, "coverage"):
            activate.activate(self.release("02", 8), self.current)

    def test_retains_previous_and_blocks_rollback(self):
        activate.activate(self.release("01"), self.current)
        old = self.current.resolve()
        activate.activate(self.release("02"), self.current)
        self.assertTrue(old.is_dir())
        with self.assertRaisesRegex(ValueError, "stale"):
            activate.activate(self.release("01"), self.current)

    @patch("download.requests.get")
    def test_latest_excludes_prereleases(self, get):
        get.return_value.content = b"""<ListBucketResult xmlns="urn:s3">
          <IsTruncated>false</IsTruncated>
          <CommonPrefixes><Prefix>release/2026-11-18.2/</Prefix></CommonPrefixes>
          <CommonPrefixes><Prefix>release/2026-11-18.10/</Prefix></CommonPrefixes>
          <CommonPrefixes><Prefix>release/2026-12-19.0-beta/</Prefix></CommonPrefixes>
        </ListBucketResult>"""
        self.assertEqual(latest_release(), "2026-11-18.10")

    def test_sync_preserves_existing_files_and_ignores_partial_update(self):
        mount = self.root / "takecare"
        mount.mkdir()
        partition = mount / "lab.json.gz"
        partition.write_bytes(b"original")
        source = self.release("01")
        sync(str(source), mount)
        self.assertEqual((mount / "before-sync/lab.json.gz").read_bytes(), b"original")
        self.assertEqual(partition.read_bytes(), (source / "lab.json.gz").read_bytes())
        sync(str(source), mount)
        manifest = json.loads((source / "manifest.json").read_bytes())
        manifest["built"] = "02"
        (source / "manifest.json").write_text(json.dumps(manifest))
        (source / "lab.json.gz").write_bytes(b"bad")
        with self.assertRaisesRegex(ValueError, "checksum"):
            sync(str(source), mount)
        self.assertEqual(json.loads((mount / "manifest.json").read_bytes())["built"], "01")

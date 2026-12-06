"""Exercise the retry and first-publish cases for an immutable crate version."""

import json
import runpy
import unittest
from pathlib import Path

registry_status = runpy.run_path(Path(__file__).with_name("crate-registry-status.py"))["registry_status"]
CHECKSUM = "a" * 64


def index(version: str, checksum: str = CHECKSUM, yanked: bool = False) -> bytes:
    return json.dumps({"vers": version, "cksum": checksum, "yanked": yanked}).encode()


class RegistryStatusTest(unittest.TestCase):
    def test_new_crate_uses_bootstrap_credential(self):
        self.assertEqual(registry_status(None, "0.1.1", CHECKSUM), "bootstrap")

    def test_next_version_uses_trusted_publishing(self):
        self.assertEqual(registry_status(index("0.1.1"), "0.1.2", CHECKSUM), "trusted")

    def test_retry_skips_only_matching_published_archive(self):
        self.assertEqual(registry_status(index("0.1.1"), "0.1.1", CHECKSUM), "published")

    def test_rejects_mismatched_or_yanked_archive_at_same_version(self):
        for entry in (index("0.1.1", "b" * 64), index("0.1.1", yanked=True)):
            with self.subTest(entry=entry), self.assertRaises(ValueError):
                registry_status(entry, "0.1.1", CHECKSUM)

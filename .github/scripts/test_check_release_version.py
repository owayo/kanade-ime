"""Exercise the workspace checks without changing a checkout."""

import unittest

from check_release_version import check_workspace


class WorkspaceTests(unittest.TestCase):
    def setUp(self):
        self.version = "26.12.101"
        self.metadata = {
            "workspace_members": ["one", "two"],
            "packages": [
                {"id": "one", "name": "app", "version": self.version},
                {"id": "two", "name": "helper", "version": self.version},
            ],
        }
        self.lock = f"""
[[package]]
name = "app"
version = "{self.version}"
[[package]]
name = "helper"
version = "{self.version}"
[[package]]
name = "helper"
version = "1.0.0"
source = "registry+https://example.com"
"""

    def test_only_local_entries_count(self):
        check_workspace(self.metadata, self.lock, self.version)

    def test_reject_missing_or_stale_lock_entry(self):
        for lock in (
            self.lock.replace('name = "helper"', 'name = "other"', 1),
            self.lock.replace(self.version, "26.12.100", 1),
        ):
            with self.subTest(lock=lock), self.assertRaises(ValueError):
                check_workspace(self.metadata, lock, self.version)

    def test_reject_stale_member_even_if_lock_matches(self):
        self.metadata["packages"][1]["version"] = "26.12.100"
        with self.assertRaisesRegex(ValueError, "helper"):
            check_workspace(self.metadata, self.lock, self.version)

    def test_reject_empty_workspace(self):
        self.metadata["workspace_members"] = []
        with self.assertRaises(ValueError):
            check_workspace(self.metadata, self.lock, self.version)

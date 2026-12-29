"""Exercise payload verification without downloading the real dictionary."""

import hashlib
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import bundled_dictionary


class DictionaryTests(unittest.TestCase):
    """Use an isolated lock and two fixture files."""

    def test_dictionary_and_notice_must_both_match_the_lock(self):
        """Reject either a missing file or a replacement of the same length."""
        with tempfile.TemporaryDirectory() as temporary:
            payload = Path(temporary)
            folder = payload / "dict"
            folder.mkdir()
            lock = payload / "dictionary.lock.toml"
            lock.write_text(
                "[dictionary]\n"
                f'sha256 = "{hashlib.sha256(b"dictionary").hexdigest()}"\n'
                f'notices_sha256 = "{hashlib.sha256(b"notice").hexdigest()}"\n'
            )
            dictionary = folder / "ipadic.hsd"
            notice = folder / "THIRD_PARTY_LICENSES.md"
            dictionary.write_bytes(b"dictionary")
            notice.write_bytes(b"notice")
            with patch.object(bundled_dictionary, "LOCK", lock):
                bundled_dictionary.verify_dictionary(payload)
                for path in [dictionary, notice]:
                    original = path.read_bytes()
                    path.unlink()
                    with self.assertRaises(ValueError):
                        bundled_dictionary.verify_dictionary(payload)
                    path.write_bytes(original[::-1])
                    with self.assertRaises(ValueError):
                        bundled_dictionary.verify_dictionary(payload)
                    path.write_bytes(original)
                    bundled_dictionary.verify_dictionary(payload)

"""Exercise payload verification without downloading the correction dictionary."""

import gzip
import hashlib
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import bundled_dictionary

FILES = {
    "kanade.knd": b"conversion",
    "ipadic.hsd": b"dictionary",
    "THIRD_PARTY_LICENSES.md": b"notice",
}
DIGESTS = {name: hashlib.sha256(data).hexdigest() for name, data in FILES.items()}


class DictionaryTests(unittest.TestCase):
    """Use an isolated lock, an isolated digest and three fixture files."""

    def setUp(self):
        """Create a payload that passes, with the digests it is checked against."""
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.payload = Path(directory.name)
        self.folder = self.payload / "dict"
        self.folder.mkdir()
        for name, data in FILES.items():
            (self.folder / name).write_bytes(data)
        lock = self.payload / "dictionary.lock.toml"
        lock.write_text(
            "[dictionary]\n"
            f'sha256 = "{DIGESTS["ipadic.hsd"]}"\n'
            f'notices_sha256 = "{DIGESTS["THIRD_PARTY_LICENSES.md"]}"\n'
        )
        self.digest = self.payload / "kanade.knd.sha256"
        self.digest.write_bytes(f"{DIGESTS['kanade.knd']}\n".encode())
        for target, value in [("LOCK", lock), ("CONVERSION_SHA256", self.digest)]:
            patcher = patch.object(bundled_dictionary, target, value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def test_every_file_must_match_its_own_digest(self):
        """Reject either a missing file or a replacement of the same length."""
        bundled_dictionary.verify_dictionary(self.payload)
        for name, data in FILES.items():
            path = self.folder / name
            with self.subTest(name=name):
                path.unlink()
                with self.assertRaises(ValueError):
                    bundled_dictionary.verify_dictionary(self.payload)
                path.write_bytes(data[::-1])
                with self.assertRaises(ValueError):
                    bundled_dictionary.verify_dictionary(self.payload)
                path.write_bytes(data)
                bundled_dictionary.verify_dictionary(self.payload)

    def test_the_digest_file_holds_one_lowercase_digest_and_a_newline(self):
        """Refuse the formats of other tools instead of guessing the digest."""
        digest = DIGESTS["kanade.knd"]
        for text in (
            "",
            digest,
            f"{digest}\n\n",
            f" {digest}\n",
            f"{digest}  kanade.knd\n",
            f"{digest.upper()}\n",
            f"{digest[:-1]}\n",
        ):
            self.digest.write_bytes(text.encode())
            with self.subTest(text=text), self.assertRaises(ValueError):
                bundled_dictionary.verify_dictionary(self.payload)


class TrackedDictionaryTests(unittest.TestCase):
    """Check the tracked files that builds expand and installers must match."""

    def test_the_tracked_dictionary_expands_to_its_digest(self):
        """A stale digest must fail here, not after both installers are built."""
        with gzip.open(bundled_dictionary.ROOT / "data/kanade.knd.gz") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        self.assertEqual(digest, bundled_dictionary.conversion_digest())

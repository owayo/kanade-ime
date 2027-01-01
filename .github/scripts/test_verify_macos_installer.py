"""Exercise the bundle checks without building, signing or mounting anything."""

import hashlib
import importlib.util
import json
import plistlib
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import bundled_dictionary

spec = importlib.util.spec_from_file_location(
    "verify_macos_installer", Path(__file__).with_name("verify-macos-installer.py")
)
installer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(installer)

VERSION = "26.11.900"
WEIGHTS = b"test model"
ANALYZER = b"analyzer"
CONVERSION = b"conversion"
CORRECTION = b"correction"
NOTICE = b"notice"


def sha256(data):
    """Return the hexadecimal digest of fixture bytes."""
    return hashlib.sha256(data).hexdigest()


MODEL = {"file": "tsumugi.gguf", "size": len(WEIGHTS), "sha256": sha256(WEIGHTS)}


class PayloadTests(unittest.TestCase):
    """Use one bundle, both as installed and inside the DMG's installer."""

    def setUp(self):
        """Create a complete bundle and the locks it is checked against."""
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        folder = Path(directory.name)
        self.container = folder / "Installer.app"
        self.payload = self.container / "Contents/Helpers/Kanade.app"
        self.contents = self.payload / "Contents"
        settings = self.contents / "Helpers/Settings.app/Contents"
        metadata = plistlib.dumps(
            {"CFBundleShortVersionString": VERSION, "CFBundleVersion": VERSION}
        )
        manifest = json.dumps({"sha256": sha256(ANALYZER)}).encode()
        for path, data in {
            self.container / "Contents/Info.plist": metadata,
            self.contents / "Info.plist": metadata,
            settings / "Info.plist": metadata,
            settings / "Resources/models/tsumugi.gguf": WEIGHTS,
            self.contents / "MacOS/kanade-project-analyzer": ANALYZER,
            self.contents / "Resources/project-analyzer.json": manifest,
            self.contents / "Resources/dict/kanade.knd": CONVERSION,
            self.contents / "Resources/dict/ipadic.hsd": CORRECTION,
            self.contents / "Resources/dict/THIRD_PARTY_LICENSES.md": NOTICE,
        }.items():
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        lock = folder / "dictionary.lock.toml"
        lock.write_text(
            f'[dictionary]\nsha256 = "{sha256(CORRECTION)}"\n'
            f'notices_sha256 = "{sha256(NOTICE)}"\n'
        )
        digest = folder / "kanade.knd.sha256"
        digest.write_bytes(f"{sha256(CONVERSION)}\n".encode())
        for target, name, value in (
            (bundled_dictionary, "LOCK", lock),
            (bundled_dictionary, "CONVERSION_SHA256", digest),
            (installer, "locked_model", lambda: MODEL),
        ):
            patcher = patch.object(target, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def verify(self):
        """Check the bundle as the DMG carries it and as the PKG installs it."""
        installer.verify_payload(self.payload, self.container, VERSION)
        installer.verify_payload(self.payload, self.payload, VERSION)

    def test_a_replaced_or_missing_payload_file_is_refused(self):
        """Cover the conversion dictionary as well as the analyzer."""
        self.verify()
        for name in (
            "Resources/dict/kanade.knd",
            "Resources/dict/ipadic.hsd",
            "MacOS/kanade-project-analyzer",
        ):
            path = self.contents / name
            original = path.read_bytes()
            with self.subTest(name=name):
                path.write_bytes(original[::-1])
                with self.assertRaises(ValueError):
                    self.verify()
                path.unlink()
                with self.assertRaises((ValueError, FileNotFoundError)):
                    self.verify()
            path.write_bytes(original)
        self.verify()

    def test_the_retired_worker_and_its_manifest_are_refused(self):
        """A bundle with either was not made by the Rust-only build."""
        for name in ("MacOS/kanade-mozc-worker", "Resources/manifest.json"):
            path = self.contents / name
            path.write_bytes(b"{}")
            with self.subTest(name=name), self.assertRaisesRegex(ValueError, "retired"):
                self.verify()
            path.unlink()
        self.verify()

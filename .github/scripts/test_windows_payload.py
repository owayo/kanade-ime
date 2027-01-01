"""Run the MSI component generator on a small payload, on any platform."""

import hashlib
import json
import subprocess
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path

from bundled_model import locked_model

SCRIPT = Path(__file__).with_name("windows-payload.py")
FILE = "{http://wixtoolset.org/schemas/v4/wxs}File"


class PayloadTests(unittest.TestCase):
    """The script reads and writes below its working directory only."""

    def setUp(self):
        """Create the files that the script reads and a few it only lists."""
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        (self.root / "Cargo.toml").write_text(
            '[workspace.package]\nversion = "26.11.900"\n'
        )
        self.payload = self.root / "artifacts/windows/payload"
        self.files = {
            "kanade-engine.exe",
            "kanade-project-analyzer.exe",
            "project-analyzer.json",
            "dict/kanade.knd",
            f"models/{locked_model()['file']}",
        }
        for name in self.files:
            path = self.payload / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("{}")

    def run_script(self):
        """Run the script as the packaging does.

        Returns:
            The completed process with its diagnostics.

        """
        return subprocess.run(
            [sys.executable, str(SCRIPT)],
            cwd=self.root,
            check=False,
            capture_output=True,
            text=True,
        )

    def test_the_msi_carries_the_dictionary_and_the_signed_analyzer_hash(self):
        """Every payload file becomes a component, also in a subfolder."""
        signed = b"signed analyzer"
        (self.payload / "kanade-project-analyzer.exe").write_bytes(signed)
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        wix = ET.parse(self.root / "artifacts/windows/Payload.wxs")
        listed = {
            Path(file.get("Source")).relative_to(self.payload).as_posix()
            for file in wix.iter(FILE)
        }
        self.assertEqual(listed, self.files)
        manifest = json.loads((self.payload / "project-analyzer.json").read_text())
        self.assertEqual(manifest["sha256"], hashlib.sha256(signed).hexdigest())

    def test_the_retired_worker_and_its_manifest_never_reach_the_msi(self):
        """Stop before writing the component list."""
        for name in ("kanade-mozc-worker.exe", "manifest.json"):
            (self.payload / name).write_text("{}")
            with self.subTest(name=name):
                result = self.run_script()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(
                    f"retired conversion worker in the MSI payload: {name}",
                    result.stderr,
                )
                self.assertFalse((self.root / "artifacts/windows/Payload.wxs").exists())
            (self.payload / name).unlink()

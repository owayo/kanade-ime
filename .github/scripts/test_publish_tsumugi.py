"""Offline tests for staging a public Tsumugi release."""

import hashlib
import tempfile
import unittest
from pathlib import Path

from publish_tsumugi import FILES, REPO, matches_hub, release_tag, stage

TAG = "v26.12.108"
MODEL = {
    "file": "tsumugi.gguf",
    "version": "26.12.100",
    "license": "LicenseRef-Kanade-Model-1.0",
    "size": 4,
    "sha256": hashlib.sha256(b"gguf").hexdigest(),
    "release_repository": REPO,
}


class PublicationTests(unittest.TestCase):
    """Only a stable, verified, explicitly selected payload may be staged."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        root = Path(self.temp.name)
        self.source = root / "model.gguf"
        self.source.write_bytes(b"gguf")
        self.dest = root / "hub"

    def stage(
        self, model=MODEL, terms="terms", notices="## Tsumugi training data\ncredits"
    ):
        stage(self.dest, self.source, model, TAG, terms, notices)

    def test_channel_and_latest_tag(self):
        release = dict(tagName=TAG, isDraft=False, isPrerelease=False)
        self.assertEqual(release_tag(release, ""), TAG)
        self.assertEqual(release_tag(release, TAG), TAG)
        for overrides in (
            dict(isDraft=True),
            dict(isPrerelease=True),
            dict(tagName=TAG + "-preview.1"),
            dict(tagName="main"),
        ):
            with self.assertRaises(ValueError):
                release_tag(release | overrides, "")
        with self.assertRaises(ValueError):
            release_tag(release, "v26.12.107")

    def test_stable_version_format(self):
        """Use the same unpadded months and counter limits as the installers."""
        release = dict(isDraft=False, isPrerelease=False)
        for tag in ("v27.1.100", "v27.9.101", "v27.10.100", "v27.12.65535"):
            with self.subTest(tag=tag):
                current = dict(release, tagName=tag)
                self.assertEqual(release_tag(current, ""), tag)
                self.assertEqual(release_tag(current, tag), tag)
        for tag in (
            "27.1.100",
            "vv27.1.100",
            "v27.0.100",
            "v27.01.100",
            "v27.13.100",
            "v27.1.99",
            "v27.1.0100",
            "v27.1.65536",
        ):
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                release_tag(dict(release, tagName=tag), "")

    def test_payload(self):
        self.source.with_name("junk.gguf").write_bytes(b"junk")
        self.stage()
        self.assertEqual({p.name for p in self.dest.iterdir()}, FILES)
        self.assertEqual((self.dest / "tsumugi.gguf").read_bytes(), b"gguf")
        card = (self.dest / "README.md").read_text(encoding="utf8")
        for value in (TAG, MODEL["version"], MODEL["sha256"], "license: other"):
            self.assertIn(value, card)
        self.assertNotIn("Mozc", card)
        files = "https://huggingface.co/owayo/Tsumugi/blob/main"
        self.assertIn(f"license_link: {files}/LICENSE\n", card)
        for filename in ("LICENSE", "NOTICE.md", "SHA256SUMS"):
            self.assertIn(f"]({files}/{filename})", card)
        self.assertEqual(
            (self.dest / "SHA256SUMS").read_bytes(),
            f"{MODEL['sha256']}  tsumugi.gguf\n".encode(),
        )
        self.assertIn("credits", (self.dest / "NOTICE.md").read_text(encoding="utf8"))
        with self.assertRaises(FileExistsError):
            self.stage()

    def test_reject_unsafe_assets(self):
        for field, value in (
            ("size", 5),
            ("sha256", "0" * 64),
            ("license", "other"),
            ("file", "../bad"),
            ("release_repository", "other/repo"),
        ):
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.stage(MODEL | {field: value})
        with self.assertRaises(ValueError):
            self.stage(terms="{{holder}}")
        with self.assertRaises(ValueError):
            self.stage(notices="")
        self.assertFalse(self.dest.exists())

    def test_verify_hub(self):
        self.stage()
        entries = []
        metadata = dict(private=False, siblings=entries)
        self.assertFalse(matches_hub(self.dest, metadata))
        for name in FILES:
            data = (self.dest / name).read_bytes()
            entry = dict(rfilename=name, size=len(data))
            if name == "tsumugi.gguf":
                entry["lfs"] = dict(sha256=MODEL["sha256"])
            else:
                blob = b"blob %d\x00" % len(data) + data
                entry["blobId"] = hashlib.sha1(blob, usedforsecurity=False).hexdigest()
            entries.append(entry)
        self.assertTrue(matches_hub(self.dest, metadata))
        with self.assertRaises(ValueError):
            matches_hub(self.dest, metadata | {"private": True})
        for name in ("tsumugi.gguf", "LICENSE"):
            with self.subTest(name=name):
                path = self.dest / name
                data = path.read_bytes()
                path.write_bytes(bytes(len(data)))
                self.assertFalse(matches_hub(self.dest, metadata))
                path.write_bytes(data)

    def test_workflow(self):
        workflow = (Path(__file__).parents[1] / "workflows/release.yml").read_text(
            encoding="utf8"
        )
        before, job = workflow.split("\n  publish-tsumugi:\n")
        job = job.split("\n  release-summary:\n")[0]
        self.assertNotIn("id-token: write", before)
        self.assertIn("needs.release.result == 'success'", job)
        self.assertIn("!inputs.dry_run", job.split("runs-on:")[0])
        self.assertIn(
            "name: Hugging Face\n      url: https://huggingface.co/owayo/Tsumugi", job
        )
        dry = before.split("\n  check-tsumugi:\n")[1]
        self.assertIn("inputs.dry_run && inputs.channel == 'model-only'", dry)
        self.assertNotIn("environment:", dry)
        self.assertNotIn("hub-sync@", dry)
        self.assertIn("publish_tsumugi.py --output hub-files", dry)
        release = before.split("\n  release:\n")[1].split("\n  check-tsumugi:\n")[0]
        self.assertNotIn("environment:", release)
        self.assertIn("softprops/action-gh-release@", release)
        self.assertIn("gh release create", release)
        self.assertIn("trusted_publishing: true", job)
        self.assertIn("delete_removed: false", job)
        self.assertIn("subdirectory: hub-files", job)
        self.assertIn("if: inputs.channel == 'stable'", before)
        self.assertIn("github.ref == 'refs/heads/main'", job)
        self.assertIn("inputs.channel == 'model-only'", job)
        self.assertIn("--check-hub", job)
        includes = job.split("include: |\n")[1].split("\n      - name:")[0].splitlines()
        self.assertEqual({line.strip() for line in includes if line.strip()}, FILES)


if __name__ == "__main__":
    unittest.main()

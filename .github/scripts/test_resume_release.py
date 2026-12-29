"""Exercise stable release recovery without a repository or GitHub access."""

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import resume_release as resume

OLD = "26.12.106"
TAG = "v26.12.107"
PARENT = "a" * 40
COMMIT = "b" * 40
HEAD = "c" * 40
OBJECT = "d" * 40
REPO = "example/ime"
CI = {"headSha": PARENT, "headBranch": "main", "event": "push", "conclusion": "success"}


def metadata(version):
    plist = (
        f"<key>CFBundleShortVersionString</key>\n <string>{version}</string>"
        f"<key>CFBundleVersion</key><string>{version}</string>"
        f"<key>Other</key><string>{OLD}</string>"
    )
    return {
        "Cargo.toml": (
            f'[workspace.package]\nversion = "{version}"\n'
            f'[workspace.dependencies]\nexample = "{OLD}"\n'
        ),
        "Cargo.lock": (
            f'[[package]]\nname = "ime"\nversion = "{version}"\n'
            f'[[package]]\nname = "xtask"\nversion = "{version}"\n'
            f'[[package]]\nname = "external"\nversion = "{OLD}"\nsource = "registry"\n'
        ),
        "packaging/macos/Info.plist": plist,
        "packaging/macos/Settings.plist": plist,
    }


class VersionTests(unittest.TestCase):
    def test_month_rollover_and_same_month(self):
        for version in (TAG[1:], "27.1.100"):
            resume.check_metadata(metadata(OLD), metadata(version), version)

    def test_refuse_skipped_counter_wrong_month_reset_or_tag_mismatch(self):
        for version in ("26.12.108", "26.11.100", "27.1.101", OLD):
            with self.subTest(version=version), self.assertRaises(ValueError):
                resume.check_metadata(metadata(OLD), metadata(version), version)
        with self.assertRaises(ValueError):
            resume.check_metadata(metadata(OLD), metadata("27.1.100"), TAG[1:])

    def test_refuse_any_other_edit_even_inside_a_version_file(self):
        for path, text in metadata(TAG[1:]).items():
            for altered in (
                text.replace(OLD, TAG[1:]),
                text.replace(TAG[1:], OLD, 1),
                text + "\n",
            ):
                with self.subTest(path=path), self.assertRaises(ValueError):
                    after = metadata(TAG[1:])
                    after[path] = altered
                    resume.check_metadata(metadata(OLD), after, TAG[1:])


class ResumeTests(unittest.TestCase):
    def setUp(self):
        self.tag = f"object {COMMIT}\ntype commit\ntag {TAG}\ntagger bot\n\n{TAG}\n"
        self.commit = f"{PARENT}\nchore(release): {TAG}\n"
        self.changes = "".join(
            f":100644 100644 {PARENT} {COMMIT} M\t{path}\n" for path in metadata(OLD)
        )
        self.runs = [CI]
        self.pages = [[{"tag_name": "v" + OLD}]]
        self.command = self.enterContext(
            patch.object(subprocess, "check_output", side_effect=self.reply)
        )

    def reply(self, args, **kwargs):
        program, verb, *rest = args
        if program == "gh":
            if verb == "run":
                self.assertIn("ci.yml", rest)
                self.assertIn(PARENT, rest)
                return json.dumps(self.runs).encode()
            self.assertEqual(verb, "api")
            self.assertIn("--paginate", rest)
            self.assertIn("--slurp", rest)
            return json.dumps(self.pages).encode()
        self.assertEqual(program, "git")
        if verb == "rev-parse":
            self.assertIn(f"refs/tags/{TAG}", rest)
            return f"{OBJECT}\n".encode()
        if verb == "cat-file":
            if rest[0] == "tag":
                self.assertEqual(rest[1], OBJECT)
                return self.tag.encode()
            sha, path = rest[1].split(":")
            return metadata({PARENT: OLD, COMMIT: TAG[1:]}[sha])[path].encode()
        if verb == "show":
            self.assertIn(COMMIT, rest)
            return self.commit.encode()
        if verb == "diff-tree":
            self.assertEqual(rest[-2:], [PARENT, COMMIT])
            return self.changes.encode()
        self.assertEqual([verb, *rest], ["merge-base", "--is-ancestor", COMMIT, HEAD])
        return b""

    def prepare(self, tag=TAG):
        return resume.prepare(tag, REPO, "main", HEAD)

    def test_uses_the_existing_commit_even_after_the_branch_advanced(self):
        self.assertEqual(self.prepare(), (COMMIT, OBJECT))
        self.command.assert_any_call(
            ["git", "merge-base", "--is-ancestor", COMMIT, HEAD]
        )

    def test_dispatch_only_exports_the_checked_tag_and_revision_on_default_branch(self):
        with tempfile.TemporaryDirectory() as folder:
            output = Path(folder) / "output"
            with patch.dict(
                os.environ,
                DEFAULT_BRANCH="main",
                GITHUB_REF="refs/tags/" + TAG,
                GITHUB_REPOSITORY=REPO,
                GITHUB_SHA=HEAD,
                RESUME_TAG=TAG,
                GITHUB_OUTPUT=str(output),
            ):
                with self.assertRaises(SystemExit):
                    resume.main()
                self.command.assert_not_called()
                self.assertFalse(output.exists())
                os.environ["GITHUB_REF"] = "refs/heads/main"
                resume.main()
                self.assertEqual(
                    output.read_text(encoding="utf-8").splitlines(),
                    [
                        f"version={TAG[1:]}",
                        f"tag={TAG}",
                        f"revision={COMMIT}",
                        f"tag_object={OBJECT}",
                    ],
                )

    def test_invalid_tags_never_reach_git(self):
        for tag in (
            TAG + "-preview.2",
            TAG + "\n",
            "HEAD",
            "v26.01.101",
            "v26.12.65536",
        ):
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                self.prepare(tag)
        self.command.assert_not_called()

    def test_requires_an_annotated_tag_and_one_release_parent(self):
        original = self.tag
        self.tag = self.tag.replace("type commit", "type tag")
        with self.assertRaises(ValueError):
            self.prepare()
        self.tag = original
        for message in (
            f"{PARENT} {HEAD}\nchore(release): {TAG}\n",
            f"{PARENT}\nother\n",
        ):
            self.commit = message
            with self.assertRaises(ValueError):
                self.prepare()

    def test_refuse_unrelated_history_and_api_failures(self):
        for verb in ("rev-parse", "merge-base", "run", "api"):

            def fail(args, verb=verb):
                if args[1] == verb:
                    raise subprocess.CalledProcessError(1, args)
                return self.reply(args)

            self.command.side_effect = fail
            with (
                self.subTest(verb=verb),
                self.assertRaises(subprocess.CalledProcessError),
            ):
                self.prepare()

    def test_refuse_extra_files_and_mode_changes(self):
        original = self.changes
        for diff in (
            original.replace("100644", "100755", 1),
            original + original.replace("Cargo.toml", "src/main.rs"),
        ):
            self.changes = diff
            with self.assertRaises(ValueError):
                self.prepare()

    def test_requires_default_branch_push_ci_for_the_exact_parent(self):
        for runs in (
            [],
            [dict(CI, headSha=HEAD)],
            [dict(CI, headBranch="other")],
            [dict(CI, event="workflow_dispatch")],
            [dict(CI, conclusion="cancelled")],
        ):
            self.runs = runs
            with self.subTest(runs=runs), self.assertRaises(ValueError):
                self.prepare()

    def test_refuse_published_release_or_draft_with_assets_on_later_page(self):
        for draft, assets in ((False, []), (True, []), (True, [{"name": "partial"}])):
            self.pages = [[], [{"tag_name": TAG, "draft": draft, "assets": assets}]]
            with self.subTest(draft=draft), self.assertRaises(ValueError):
                self.prepare()

    def test_refuse_unexpected_release_responses(self):
        for pages in ([], [{}], [[], {"error": "unavailable"}], [[{}]]):
            self.pages = pages
            with self.subTest(pages=pages), self.assertRaises(ValueError):
                self.prepare()


if __name__ == "__main__":
    unittest.main()

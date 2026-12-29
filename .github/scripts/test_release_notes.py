import hashlib
import unittest
import urllib.error
from unittest.mock import patch

import release_notes
from bundled_model import INSTALLERS, PREVIEW_INSTALLERS, ROOT, WINDOWS_INSTALLER

WEIGHTS = b"test model"
OTHER = b"model of an earlier lock"
MODEL = {
    "version": "26.11.900",
    "file": "tsumugi.gguf",
    "size": 66507360,
    "sha256": hashlib.sha256(WEIGHTS).hexdigest(),
}
APP = dict.fromkeys(INSTALLERS, b"installer")


def release(tag, published, files, prerelease=True):
    return {
        "tag_name": tag,
        "prerelease": prerelease,
        "published_at": published,
        "assets": [
            {"name": name, "digest": "sha256:" + hashlib.sha256(content).hexdigest()}
            for name, content in files.items()
        ],
    }


class ComparedReleaseTests(unittest.TestCase):
    def test_versioned_attachments_are_compared(self):
        old = release(
            "v26.11.100",
            "2026-11-01T00:00:00Z",
            {
                "kanade-ime-26.11.100-aarch64-apple-darwin.pkg": b"installer",
                "kanade-ime-26.11.100-x86_64-pc-windows-msvc.exe": b"installer",
                "tsumugi-kanade-26.11.100.gguf": OTHER,
            },
            prerelease=False,
        )
        previous = release_notes.compared([old], "v26.11.101", False)
        self.assertEqual(previous, old)
        self.assertTrue(release_notes.replaced(MODEL, previous))

    def test_a_stable_pkg_is_a_previous_stable_release(self):
        earlier = release(
            "v1",
            "2026-11-01T00:00:00Z",
            dict.fromkeys(PREVIEW_INSTALLERS, b"installer"),
            prerelease=False,
        )
        self.assertEqual(release_notes.compared([earlier], "v2", False), earlier)
        self.assertIsNone(release_notes.compared([earlier], "v2-preview.2", True))

    def test_the_latest_other_release_of_the_channel_with_installers_is_compared(self):
        listing = [
            release("v3-preview.9", "2026-11-09T00:00:00Z", APP),
            release("v3", "2026-11-08T00:00:00Z", APP, prerelease=False),
            # Not a release of the app: it only carries a model.
            release("model-only", "2026-11-07T00:00:00Z", {MODEL["file"]: OTHER}),
            release(
                "v2-preview.6",
                "2026-11-06T00:00:00Z",
                {WINDOWS_INSTALLER: b"installer"},
            ),
            release("v2-preview.4", "2026-11-04T00:00:00Z", APP),
            release("v1", "2026-11-01T00:00:00Z", APP, prerelease=False),
        ]
        preview = release_notes.compared(listing, "v3-preview.9", True)
        self.assertEqual(preview["tag_name"], "v2-preview.6")
        stable = release_notes.compared(listing, "v3", False)
        self.assertEqual(stable["tag_name"], "v1")
        self.assertIsNone(release_notes.compared(listing[:1], "v3-preview.9", True))


class UpdateNoticeTests(unittest.TestCase):
    def test_a_change_is_stated_only_when_the_compared_release_shows_it(self):
        changed = release("v1", "2026-11-01T00:00:00Z", {MODEL["file"]: OTHER})
        notice = release_notes.update_notice(MODEL, changed)
        lead = "`v1` と比べて、同梱モデルが Tsumugi 26.11.900 に替わりました。"
        self.assertEqual(notice, lead + release_notes.STEPS)
        same = release("v1", "2026-11-01T00:00:00Z", {MODEL["file"]: WEIGHTS})
        without_model = release("v1", "2026-11-01T00:00:00Z", APP)
        without_digest = release("v1", "2026-11-01T00:00:00Z", {MODEL["file"]: OTHER})
        del without_digest["assets"][0]["digest"]
        for unknown in (same, without_model, without_digest, None):
            self.assertEqual(
                release_notes.update_notice(MODEL, unknown), release_notes.STEPS
            )

    def test_the_steps_explain_when_the_new_model_is_ready(self):
        self.assertIn("インストーラーで新しいモデルの利用条件", release_notes.STEPS)
        self.assertIn("検証完了後から AI 変換を使えます", release_notes.STEPS)


class TextTests(unittest.TestCase):
    def test_both_channels_name_the_ai_conversion_option_in_settings(self):
        panel = ROOT / "crates/kanade-ui/src/native/model_panel.rs"
        action = "有効にする"
        self.assertIn(f'"llm-enabled", "{action}"', panel.read_text(encoding="utf-8"))

        stable = release_notes.stable(MODEL, None, tag="v26.11.901")
        preview = release_notes.preview(
            "v26.11.901-preview.5", "26.11.901", MODEL, None, "https://ci.invalid/1"
        )
        for channel, text in (("stable", stable), ("preview", preview)):
            with self.subTest(channel=channel):
                self.assertIn(f"「入力・変換」→「AI変換」で「{action}」", text)
                self.assertNotIn("同意して使う", text)
                self.assertRegex(text, r"初回は[^。]*利用条件[^。]*確認")

    def test_stable_notes_include_the_model_digest_and_installer_checksums(self):
        for package in ("pkg", "dmg"):
            with self.subTest(package=package):
                text = release_notes.stable(
                    MODEL, None, tag="v26.11.901", macos_package=package
                )
                guidance, model, _ = text.split("\n\n", 2)
                self.assertIn(f"モデルの SHA-256 は `{MODEL['sha256']}`", model)
                self.assertIn("`SHA256SUMS-26.11.901.txt`で照合してから", guidance)

    def test_unnotarized_stable_notes_describe_each_platform(self):
        for unsigned, expected in ((True, "未署名"), (False, "署名済み")):
            text = release_notes.stable(
                MODEL,
                None,
                tag="v26.11.901",
                macos_package="pkg",
                unsigned_windows=unsigned,
            )
            self.assertIn("未署名・未公証のPKG", text)
            self.assertIn(f"WindowsのEXEは{expected}", text)
            self.assertNotIn("DMG", text)

    def test_a_preview_names_the_model_the_notice_and_the_installer_tests(self):
        previous = release(
            "v1-preview.4", "2026-11-01T00:00:00Z", {"tsumugi.gguf": OTHER}
        )
        text = release_notes.preview(
            "v26.11.901-preview.5", "26.11.901", MODEL, previous, "https://ci.invalid/1"
        )
        paragraphs = text.removesuffix("\n").split("\n\n")
        self.assertEqual(len(paragraphs), 6)
        self.assertIn("Kanade 26.11.901 のプレビュー版", paragraphs[0])
        self.assertIn("PKG は未署名・未公証", paragraphs[0])
        self.assertIn("macOS プレビュー版のインストール手順", paragraphs[0])
        self.assertEqual(
            paragraphs[1],
            "Tsumugi 26.11.900（66,507,360 バイト）を同梱しています。",
        )
        self.assertTrue(paragraphs[2].startswith("`v1-preview.4` と比べて、"))
        self.assertIn(MODEL["sha256"], paragraphs[3])
        self.assertIn(
            "インストーラーは添付の `SHA256SUMS-26.11.901-preview.5.txt` で照合できます。",
            paragraphs[3],
        )
        self.assertIn("`tsumugi-kanade-26.11.901-preview.5.gguf`", paragraphs[4])
        self.assertEqual(paragraphs[5], "[インストーラーの検査](https://ci.invalid/1)")
        self.assertTrue(text.endswith("検査](https://ci.invalid/1)\n"))

    def test_a_stable_release_keeps_its_guidance_and_adds_the_notice(self):
        text = release_notes.stable(MODEL, None, tag="v26.11.901")
        paragraphs = text.removesuffix("\n").split("\n\n")
        self.assertEqual(len(paragraphs), 4)
        self.assertIn("macOSはDMG内の「Kanade インストーラー.app」", paragraphs[0])
        self.assertIn("Tsumugi 26.11.900", paragraphs[1])
        self.assertEqual(paragraphs[2], release_notes.STEPS)
        self.assertIn("`tsumugi-kanade-26.11.901.gguf`", paragraphs[3])


class ListingTests(unittest.TestCase):
    def test_a_listing_that_fails_leaves_the_steps_without_a_comparison(self):
        refusals = (
            ValueError("GitHub answered 403"),
            urllib.error.URLError("no route"),
        )
        for refusal in refusals:
            with patch.object(release_notes, "releases", side_effect=refusal):
                found = release_notes.previous_release("example/ime", "v2", True)
            self.assertIsNone(found)

    def test_the_listing_is_read_from_the_repository_being_released(self):
        listing = [release("v1-preview.4", "2026-11-01T00:00:00Z", APP)]
        with patch.object(release_notes, "releases", return_value=iter(listing)) as api:
            found = release_notes.previous_release("example/ime", "v2-preview.6", True)
        api.assert_called_once_with("example/ime")
        self.assertEqual(found["tag_name"], "v1-preview.4")


if __name__ == "__main__":
    unittest.main()

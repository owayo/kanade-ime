"""Publish the exact Tsumugi GGUF in the latest stable Kanade release."""

import argparse
import hashlib
import json
import shutil
import subprocess
import tempfile
import tomllib
import urllib.request
from pathlib import Path

from bundled_model import ROOT, asset_name, verify_model
from resume_release import version_parts

REPO = "owayo/kanade-ime"
FILES = {"README.md", "LICENSE", "NOTICE.md", "SHA256SUMS", "tsumugi.gguf"}


def release_tag(release, expected):
    """Check the latest release against the installer's version rules.

    Returns:
        The published stable tag, including its leading v.

    Raises:
        ValueError: The release is not stable or differs from the requested tag.

    """
    tag = release["tagName"]
    if release["isDraft"] or release["isPrerelease"] or not tag.startswith("v"):
        raise ValueError("Expected a published stable Kanade release")
    version_parts(tag[1:])
    if expected and tag != expected:
        raise ValueError("The requested tag is no longer the latest stable release")
    return tag


def model_card(model, tag):
    """Describe the model separately from the installer version."""
    url = f"https://github.com/{REPO}"
    files = "https://huggingface.co/owayo/Tsumugi/blob/main"
    return f"""---
language: ja
license: other
license_name: kanade-model-1.0
license_link: {files}/LICENSE
inference: false
tags:
- gguf
- japanese-ime
- kana-kanji-conversion
---

# Tsumugi（つむぎ）

Tsumugi は [Kanade IME]({url}) の日本語入力用モデルです。読みとカーソル直前の文脈から、
Kanade が提案した変換候補を比較します。たとえば「のります」の表記を「車に乗ります」と
「雑誌に載ります」で使い分けます。推論は端末の CPU で行います。

| 項目 | 内容 |
|---|---|
| モデル | Tsumugi {model["version"]} |
| 同梱する正式版 | [Kanade {tag}]({url}/releases/tag/{tag}) |
| ファイル | `tsumugi.gguf`（F16、{model["size"]:,} バイト） |
| SHA-256 | `{model["sha256"]}` |
| 配布元 | Kanade |

## 使い方と制限

Windows と macOS の公式インストーラーにはこのモデルが含まれます。
Kanade の設定で「入力・変換」から「AI変換」を有効にしてください。
Kanade は登録済みの重みだけを読み込みます。モデルだけを更新すると、アプリの版と合わず
利用できない場合があります。

候補に正しい表記がない場合や文脈が短い場合には誤変換が起こります。
[採点方法]({url}/blob/{tag}/docs/llm.md)と[測定条件・評価結果]({url}/blob/{tag}/docs/accuracy.md)を参照してください。

## 利用条件

重みには [Kanade モデルライセンス 1.0]({files}/LICENSE) が適用されます。
個人の非業務・非収益利用と非営利の学術研究・教育、公式 Kanade での業務利用が認められます。
公式 Kanade 以外での業務利用・収益利用には制限があります。取得・再配布の前に全文をお読みください。

[学習に使った資料の出典と利用条件]({files}/NOTICE.md) · [チェックサム]({files}/SHA256SUMS)
"""


def stage(directory, source, model, tag, terms, notices):
    """Build a fresh, explicit allowlist from a verified release asset."""
    if (
        model["license"] != "LicenseRef-Kanade-Model-1.0"
        or model["file"] != "tsumugi.gguf"
        or model["release_repository"] != REPO
    ):
        raise ValueError("Review the model identity and license before publishing")
    if not terms.strip() or "{{" in terms or "## Tsumugi training data" not in notices:
        raise ValueError("Missing license or attribution")
    verify_model(source, model)
    directory.mkdir()
    shutil.copyfile(source, directory / "tsumugi.gguf")
    verify_model(directory / "tsumugi.gguf", model)
    notice = notices[notices.index("## Tsumugi training data") :]
    for name, text in {
        "LICENSE": terms,
        "NOTICE.md": f"# Tsumugi {model['version']}\n\n[Third-party notices](https://github.com/{REPO}/blob/{tag}/docs/third-party.md)\n\n{notice}",
        "README.md": model_card(model, tag),
        "SHA256SUMS": f"{model['sha256']}  tsumugi.gguf\n",
    }.items():
        (directory / name).write_text(text, encoding="utf-8", newline="\n")
    if {p.name for p in directory.iterdir()} != FILES:
        raise ValueError("Unexpected files in the publication directory")


def gh(*args):
    """Read public release metadata from GitHub."""
    return subprocess.check_output(["gh", *args]).decode("utf-8")


def latest(expected):
    """Resolve only the latest stable release."""
    release = gh(
        "release", "view", "--repo", REPO, "--json", "tagName,isDraft,isPrerelease"
    )
    return release_tag(json.loads(release), expected)


def matches_hub(directory, metadata):
    """Compare the LFS digest and Git blob IDs for one public Hub revision."""
    if metadata["private"]:
        raise ValueError("The target model is not public")
    entries = {entry["rfilename"]: entry for entry in metadata["siblings"]}
    for name in FILES:
        path = directory / name
        entry = entries.get(name)
        if not entry or entry["size"] != path.stat().st_size:
            return False
        if name == "tsumugi.gguf":
            with path.open("rb") as source:
                digest = hashlib.file_digest(source, "sha256").hexdigest()
            if entry.get("lfs", {}).get("sha256") != digest:
                return False
        else:
            data = path.read_bytes()
            header = f"blob {len(data)}\0".encode()
            if (
                entry["blobId"]
                != hashlib.sha1(header + data, usedforsecurity=False).hexdigest()
            ):
                return False
    return True


def check_hub(directory):
    """Require the complete verified payload after publication."""
    with urllib.request.urlopen(
        "https://huggingface.co/api/models/owayo/Tsumugi?blobs=true", timeout=30
    ) as response:
        metadata = json.load(response)
    if not matches_hub(directory, metadata):
        raise ValueError("Hub files do not match the release payload")
    print(f"Verified https://huggingface.co/owayo/Tsumugi/tree/{metadata['sha']}")


def main():
    """Download and stage the model without requiring Hub credentials."""
    parser = argparse.ArgumentParser()
    parser.add_argument("--expected-tag", default="")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--check-hub", action="store_true")
    args = parser.parse_args()
    if args.check_hub:
        check_hub(args.output)
        return
    tag = latest(args.expected_tag)

    def read_tag(path):
        return gh(
            "api",
            f"repos/{REPO}/contents/{path}?ref={tag}",
            "-H",
            "Accept: application/vnd.github.raw+json",
        )

    (model,) = tomllib.loads(read_tag("locks/llm.lock.toml"))["model"].values()
    terms = (ROOT / "docs/tsumugi-license.md").read_text(encoding="utf-8")
    notices = read_tag("docs/third-party.md")
    with tempfile.TemporaryDirectory() as tmp:
        name = asset_name("tsumugi.gguf", tag)
        subprocess.run(
            [
                "gh",
                "release",
                "download",
                tag,
                "--repo",
                REPO,
                "--pattern",
                name,
                "--dir",
                tmp,
            ],
            check=True,
        )
        stage(args.output, Path(tmp) / name, model, tag, terms, notices)
    latest(tag)
    print(f"Kanade {tag} / Tsumugi {model['version']} / {model['sha256']}")


if __name__ == "__main__":
    main()

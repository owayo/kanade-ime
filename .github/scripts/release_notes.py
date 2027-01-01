"""Write the text of a release: what it bundles and what an update needs."""

import argparse
from pathlib import Path

from bundled_model import (
    INSTALLERS,
    PREVIEW_INSTALLERS,
    WINDOWS_INSTALLER,
    asset_name,
    locked_model,
    releases,
)

# The engine stops using an imported model that is not the bundled one. The
# candidate window then asks for the settings, and the settings say what to do.
# The steps are right whichever version was installed.
STEPS = (
    "モデルが替わった場合は、インストーラーで新しいモデルの利用条件と端末内処理に"
    "同意すると、検証完了後から AI 変換を使えます。後から有効にするには、"
    "Kanade の設定の「入力・変換」→「AI変換」で「有効にする」を選びます。"
    "初回は、表示された利用条件と端末内処理の内容を確認してから選んでください。"
)


def compared(listing: list, tag: str, prerelease: bool) -> dict | None:
    """Pick the release that people on this channel most likely update from.

    Returns:
        The latest other release that carries the installers for this channel.

    """
    # Preview releases have used different macOS formats and sometimes only Windows.
    formats = [(WINDOWS_INSTALLER,)] if prerelease else [INSTALLERS, PREVIEW_INSTALLERS]
    earlier = [
        release
        for release in listing
        if release["tag_name"] != tag
        and release["prerelease"] == prerelease
        and any(
            set(names) <= {asset["name"] for asset in release["assets"]}
            for installers in formats
            for names in (
                installers,
                tuple(asset_name(name, release["tag_name"]) for name in installers),
            )
        )
    ]
    return max(earlier, key=lambda release: release["published_at"], default=None)


def replaced(model: dict, release: dict | None) -> bool:
    """Tell whether a release is known to bundle another model than the locked one.

    Returns:
        False also when the release does not say which model it bundles.

    """
    if release is None:
        return False
    digests = {asset["name"]: asset.get("digest") for asset in release["assets"]}
    known = digests.get(
        asset_name(model["file"], release["tag_name"]), digests.get(model["file"])
    )
    return known is not None and known != "sha256:" + model["sha256"]


def update_notice(model: dict, previous: dict | None) -> str:
    """Tell people who update what the bundled model needs from them.

    Returns:
        The steps, led by the change when the compared release shows one.

    """
    if not replaced(model, previous):
        return STEPS
    return (
        f"`{previous['tag_name']}` と比べて、同梱モデルが "
        f"Tsumugi {model['version']} に替わりました。{STEPS}"
    )


def bundled(model: dict) -> str:
    """Name the model bundled by the installers.

    Returns:
        One sentence with the version and the byte count.

    """
    size = f"{model['size']:,}"
    return f"Tsumugi {model['version']}（{size} バイト）を同梱しています。"


def model_checksum(model: dict) -> str:
    """Return the SHA-256 sentence shared by both release channels."""
    return f"モデルの SHA-256 は `{model['sha256']}` です。"


def preview(tag: str, version: str, model: dict, previous: dict | None, ci: str) -> str:
    """Compose the text of a preview release.

    Returns:
        Markdown paragraphs.

    """
    opening = (
        f"Kanade {version} のプレビュー版です。Windows x64 の EXE は未署名、"
        "Apple Silicon Mac の PKG は未署名・未公証です。"
        f"Macでは同じリリースの `{asset_name('SHA256SUMS', tag)}` で照合してから PKG を開いてください。"
        "[macOS プレビュー版のインストール手順]"
        "(https://github.com/owayo/kanade-ime/blob/main/docs/distribution.md#macos-プレビュー版のpkg)"
    )
    notice = update_notice(model, previous)
    checksum = (
        f"{model_checksum(model)}"
        f"インストーラーは添付の `{asset_name('SHA256SUMS', tag)}` で照合できます。"
    )
    attached = (
        f"`{asset_name(model['file'], tag)}` は同梱しているモデルの写しで、"
        "インストーラーのビルドが取得するために添付しています。"
        "利用するときにダウンロードする必要はありません。"
    )
    tests = f"[インストーラーの検査]({ci})"
    paragraphs = [opening, bundled(model), notice, checksum, attached, tests]
    return "\n\n".join(paragraphs) + "\n"


def stable(
    model: dict,
    previous: dict | None,
    *,
    tag: str,
    macos_package: str = "dmg",
    unsigned_windows: bool = False,
) -> str:
    """Compose the text that precedes the generated notes of a stable release.

    Returns:
        Markdown paragraphs.

    """
    mac = (
        "macOSは未署名・未公証のPKGを開きます。"
        if macos_package == "pkg"
        else "macOSはDMG内の「Kanade インストーラー.app」を起動します。DMGはDeveloper IDで署名・公証済みです。"
    )
    windows = (
        "WindowsのEXEは未署名です。"
        if unsigned_windows
        else "WindowsのEXEは署名済みです。"
    )
    guidance = (
        "Windows x64とApple Silicon Mac向けの日本語入力IMEです。\n"
        f"`{asset_name('SHA256SUMS', tag)}`で照合してから、インストーラーを開いてください。\n"
        f"{mac}{windows}\n"
        "[配布とインストール](https://github.com/owayo/kanade-ime/blob/main/docs/distribution.md)"
    )
    attached = (
        f"`{asset_name(model['file'], tag)}` は同梱しているモデルの写しです。"
        "インストーラーのビルドが取得するために添付しています。"
    )
    model_info = bundled(model) + model_checksum(model)
    paragraphs = [guidance, model_info, update_notice(model, previous), attached]
    return "\n\n".join(paragraphs) + "\n"


def previous_release(repository: str, tag: str, prerelease: bool) -> dict | None:
    """Find the release to compare with, without holding up the publication.

    Returns:
        None also when the releases cannot be listed: the steps hold without it.

    """
    try:
        listing = list(releases(repository))
    except (ValueError, OSError) as error:
        print(f"::warning::The notes omit the model comparison: {error}")
        return None
    return compared(listing, tag, prerelease)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("channel", choices=["preview", "stable"])
    parser.add_argument("--tag", required=True)
    parser.add_argument("--repo", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--version", help="the workspace version of a preview")
    parser.add_argument("--ci", help="the installer tests of a preview")
    parser.add_argument("--macos-package", choices=["dmg", "pkg"], default="dmg")
    parser.add_argument("--unsigned-windows", action="store_true")
    args = parser.parse_args()
    model = locked_model()
    if args.channel == "stable":
        text = stable(
            model,
            previous_release(args.repo, args.tag, False),
            tag=args.tag,
            macos_package=args.macos_package,
            unsigned_windows=args.unsigned_windows,
        )
    elif not args.version or not args.ci:
        parser.error("preview requires --version and --ci")
    else:
        previous = previous_release(args.repo, args.tag, True)
        text = preview(args.tag, args.version, model, previous, args.ci)
    args.output.write_text(text, encoding="utf-8")

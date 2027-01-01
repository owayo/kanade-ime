"""Verify an interrupted stable release without checking out or running the tag."""

import json
import os
import re
import subprocess
import tomllib

PLISTS = ("packaging/macos/Info.plist", "packaging/macos/Settings.plist")
FILES = ("Cargo.toml", "Cargo.lock", *PLISTS)


def command(*args: str) -> str:
    """Run a read-only Git or GitHub CLI command.

    Returns:
        UTF-8 output with the exact line endings of Git blobs.

    """
    return subprocess.check_output(list(args)).decode("utf-8")


def version_parts(value: str) -> tuple[int, int, int]:
    """Parse a stable version within the installer's limits.

    Returns:
        The release year, month and counter.

    Raises:
        ValueError: The format or one of the version components is invalid.

    """
    if not re.fullmatch(r"(0|[1-9][0-9]?)\.([1-9]|1[0-2])\.[1-9][0-9]{2,4}", value):
        raise ValueError("Expected an unpadded stable version yy.m.counter")
    year, month, counter = map(int, value.split("."))
    if counter > 65535:
        raise ValueError("Version exceeds the installer counter limit")
    return year, month, counter


def check_metadata(before: dict[str, str], after: dict[str, str], version: str) -> None:
    """Reconstruct the xtask edits for the tag's month, even after a rollover.

    Raises:
        ValueError: The counter or the contents differ from the version bump.

    """
    manifest = before["Cargo.toml"]
    old = tomllib.loads(manifest)["workspace"]["package"]["version"]
    year, month, counter = version_parts(version)
    old_year, old_month, previous = version_parts(old)
    period = (year, month)
    prior = (old_year, old_month)
    if period < prior or counter != (previous + 1 if period == prior else 100):
        raise ValueError("Tag is not the next version for its release month")

    expected = before.copy()
    expected["Cargo.toml"] = manifest.replace(
        f'[workspace.package]\nversion = "{old}"',
        f'[workspace.package]\nversion = "{version}"',
    )
    # A registry dependency can have the same version as the workspace.
    lock = before["Cargo.lock"]
    for package in tomllib.loads(lock)["package"]:
        if "source" not in package and package["version"] == old:
            entry = f'[[package]]\nname = "{package["name"]}"\nversion = '
            if lock.count(f'{entry}"{old}"') != 1:
                raise ValueError("Ambiguous workspace version in Cargo.lock")
            lock = lock.replace(f'{entry}"{old}"', f'{entry}"{version}"')
    expected["Cargo.lock"] = lock
    for path in PLISTS:
        for key in ("CFBundleShortVersionString", "CFBundleVersion"):
            expected[path], count = re.subn(
                rf"(<key>{key}</key>\s*<string>){re.escape(old)}</string>",
                rf"\g<1>{version}</string>",
                expected[path],
            )
            if count != 1:
                raise ValueError(f"Expected one {key} at the parent version in {path}")
    for path in FILES:
        if expected[path] == before[path] or expected[path] != after[path]:
            raise ValueError(f"Unexpected version change in {path}")


def check_commit(tag: str, tag_object: str, head: str) -> tuple[str, str]:
    """Check the tag and the version update against default-branch history.

    Returns:
        The tagged commit and its only parent.

    Raises:
        ValueError: The tag or commit differs from a stable version update.

    """
    annotation = command("git", "cat-file", "tag", tag_object)
    match = re.fullmatch(
        rf"object ([0-9a-f]{{40}})\ntype commit\ntag {re.escape(tag)}\n"
        rf"tagger [^\n]+\n\n{re.escape(tag)}\n",
        annotation,
    )
    if not match:
        raise ValueError("Expected an annotated stable tag pointing to one commit")
    revision = match[1]
    command("git", "merge-base", "--is-ancestor", revision, head)
    message = command("git", "show", "-s", "--format=%P%n%B", revision)
    parent, _, body = message.partition("\n")
    if (
        not re.fullmatch(r"[0-9a-f]{40}", parent)
        or body.rstrip("\n") != f"chore(release): {tag}"
    ):
        raise ValueError("Expected a release commit with a single parent")
    changes = command(
        "git",
        "diff-tree",
        "--ignore-submodules=none",
        "--no-renames",
        "--no-commit-id",
        "-r",
        "--raw",
        parent,
        revision,
    )
    paths = []
    for line in changes.splitlines():
        info, path = line.split("\t")
        if not info.startswith(":100644 100644 ") or not info.endswith(" M"):
            raise ValueError("Only regular file edits can be resumed")
        paths.append(path)
    if sorted(paths) != sorted(FILES):
        raise ValueError("Release must change exactly the four version files")

    def metadata(sha):
        return {
            path: command("git", "cat-file", "blob", f"{sha}:{path}") for path in FILES
        }

    check_metadata(metadata(parent), metadata(revision), tag[1:])
    return revision, parent


def prepare(tag: str, repo: str, branch: str, head: str) -> tuple[str, str]:
    """Check the interrupted release before starting either platform build.

    Returns:
        The build revision and the tag object to recheck at publication.

    Raises:
        ValueError: The tag, CI result or release state precludes recovery.

    """
    if not tag.startswith("v"):
        raise ValueError("Expected a stable release tag starting with v")
    version_parts(tag[1:])
    tag_object = command("git", "rev-parse", "--verify", f"refs/tags/{tag}").strip()
    revision, parent = check_commit(tag, tag_object, head)
    runs = command(
        "gh",
        "run",
        "list",
        "--repo",
        repo,
        "--workflow",
        "ci.yml",
        "--branch",
        branch,
        "--commit",
        parent,
        "--event",
        "push",
        "--status",
        "success",
        "--json",
        "headSha,headBranch,event,conclusion",
    )
    expected = {
        "headSha": parent,
        "headBranch": branch,
        "event": "push",
        "conclusion": "success",
    }
    if expected not in json.loads(runs):
        raise ValueError("Default-branch push CI must pass on the release parent")

    # Include drafts, since a failed publication may have uploaded some files.
    pages = json.loads(
        command(
            "gh", "api", "--paginate", "--slurp", f"repos/{repo}/releases?per_page=100"
        )
    )
    if not pages or not all(isinstance(page, list) for page in pages):
        raise ValueError("Could not list all releases")
    for page in pages:
        for item in page:
            if not item.get("tag_name"):
                raise ValueError("Release is missing its tag name")
            if item["tag_name"] == tag:
                raise ValueError("Cannot resume an existing release or draft")
    return revision, tag_object


def main() -> None:
    """Expose a verified release to the build and publication jobs.

    Raises:
        SystemExit: The workflow was dispatched outside the default branch.

    """
    tag = os.environ["RESUME_TAG"]
    branch = os.environ["DEFAULT_BRANCH"]
    if os.environ["GITHUB_REF"] != f"refs/heads/{branch}":
        raise SystemExit("Run Release from the default branch")
    revision, tag_object = prepare(
        tag, os.environ["GITHUB_REPOSITORY"], branch, os.environ["GITHUB_SHA"]
    )
    print(f"Resuming {tag} at {revision}")
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as output:
        print(
            f"version={tag[1:]}",
            f"tag={tag}",
            f"revision={revision}",
            f"tag_object={tag_object}",
            sep="\n",
            file=output,
        )


if __name__ == "__main__":
    main()

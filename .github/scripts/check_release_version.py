"""Validate the candidate release before committing it on the runner."""

import json
import sys
import tomllib
from pathlib import Path

from resume_release import FILES, check_metadata, command


def check_workspace(metadata: dict, lock: str, version: str) -> None:
    """Match every Cargo workspace member to its local lockfile entry.

    Raises:
        ValueError: The workspace is empty or a version does not match.

    """
    packages = {p["id"]: p for p in metadata["packages"]}
    locked = {
        p["name"]: p["version"]
        for p in tomllib.loads(lock)["package"]
        if "source" not in p
    }
    if not metadata["workspace_members"]:
        raise ValueError("Empty release workspace")
    for member in metadata["workspace_members"]:
        package = packages[member]
        name = package["name"]
        if package["version"] != version or locked.get(name) != version:
            raise ValueError(
                f"Expected {name} at {version} in Cargo metadata and Cargo.lock"
            )


if __name__ == "__main__":
    version = sys.argv[1]
    before = {
        path: command("git", "cat-file", "blob", f"HEAD:{path}") for path in FILES
    }
    after = {path: Path(path).read_bytes().decode("utf-8") for path in FILES}
    check_metadata(before, after, version)
    check_workspace(json.load(sys.stdin), after["Cargo.lock"], version)

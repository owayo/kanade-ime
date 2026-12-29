"""Require the CI compiler and mise pin to match the workspace MSRV."""

import subprocess
import tomllib
from pathlib import Path


def main():
    """Compare all three versions before building the workspace.

    Raises:
        SystemExit: The versions do not match.

    """
    with Path("Cargo.toml").open("rb") as manifest:
        declared = tomllib.load(manifest)["workspace"]["package"]["rust-version"]
    with Path("mise.toml").open("rb") as tools:
        pinned = tomllib.load(tools)["tools"]["rust"]["version"]
    compiler = subprocess.check_output(["rustc", "--version"], text=True).split()[1]
    if declared != pinned or compiler != declared:
        raise SystemExit(
            f"Rust version mismatch: Cargo.toml={declared}, "
            f"mise.toml={pinned}, rustc={compiler}"
        )


if __name__ == "__main__":
    main()

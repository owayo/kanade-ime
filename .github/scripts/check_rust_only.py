"""Refuse the retired conversion engine, its worker and its build system."""

import os
import subprocess
import tomllib
from pathlib import Path, PurePosixPath

ROOT = Path(__file__).resolve().parents[2]
# The engine's checkout, the worker that linked it and the crate that ran the worker.
RETIRED = ("third_party/mozc/", "mozc-worker/", "crates/kanade-mozc/")
BAZEL = ("BUILD", "WORKSPACE")


def tracked(root: Path) -> list[tuple[str, str]]:
    """List the tracked files that the working tree still has.

    Returns:
        The Git mode of each file and its path relative to the root.

    """
    listing = subprocess.check_output(
        ["git", "ls-files", "--stage", "-z"], cwd=root, encoding="utf-8"
    )
    entries = (line.split("\t", 1) for line in listing.split("\0") if line)
    return [
        (info.split(" ", 1)[0], path)
        for info, path in entries
        if os.path.lexists(root / path)
    ]


def findings(root: Path, entries: list[tuple[str, str]]) -> list[str]:
    """Describe each way back to the retired engine.

    Notices and history may name it: the dictionary derives from its public data.

    Returns:
        One line per finding. None are left when Rust is the only engine.

    """
    found = []
    for mode, path in entries:
        name = PurePosixPath(path).name
        if mode == "160000" or path == ".gitmodules":
            found.append(f"{path}: Git submodule")
        elif path.startswith(RETIRED):
            found.append(f"{path}: source of the retired engine")
        elif name in BAZEL or ".bazel" in name or name.endswith(".bzl"):
            found.append(f"{path}: Bazel definition")
        elif mode in {"100644", "100755"} and name.endswith(".rs"):
            # Include platform-specific and ignored tests. They may compile
            # successfully but try to launch the old worker at runtime.
            source = (root / path).read_text(encoding="utf-8").lower()
            for marker in (
                "kanade_mozc_worker",
                "kanade-mozc-worker",
                "artifacts/mozc/",
            ):
                if marker in source:
                    found.append(f"{path}: {marker}")

    def table(file):
        return tomllib.loads((root / file).read_text(encoding="utf-8"))

    mise = table("mise.toml")
    for file, names in [
        ("mise.toml", [*mise["tools"], *mise.get("env", {})]),
        ("mise.lock", table("mise.lock")["tools"]),
    ]:
        found += [f"{file}: {name}" for name in names if "bazel" in name.lower()]
    if any(p["name"] == "kanade-mozc" for p in table("Cargo.lock")["package"]):
        found.append("Cargo.lock: kanade-mozc")
    for workflow in sorted((root / ".github/workflows").glob("*.y*ml")):
        text = workflow.read_text(encoding="utf-8").lower()
        for word in ("mozc", "bazel", "submodules:"):
            if word in text:
                found.append(f"{workflow.name}: {word}")
    return found


def main() -> None:
    """Check this checkout.

    Raises:
        SystemExit: Something of the retired engine is back.

    """
    if found := findings(ROOT, tracked(ROOT)):
        raise SystemExit("\n  ".join(["Rust is the only conversion engine:", *found]))
    print("Rust is the only conversion engine")


if __name__ == "__main__":
    main()

"""Check the correction dictionary and its notices in an installer payload."""

import argparse
import hashlib
import tomllib
from pathlib import Path

LOCK = Path(__file__).resolve().parents[2] / "locks/dictionary.lock.toml"


def verify_dictionary(resources: Path) -> None:
    """Verify both files against the pinned IPAdic release.

    Raises:
        ValueError: A file is missing, linked or has the wrong digest.

    """
    with LOCK.open("rb") as stream:
        locked = tomllib.load(stream)["dictionary"]
    folder = resources / "dict"
    for name, key in [
        ("ipadic.hsd", "sha256"),
        ("THIRD_PARTY_LICENSES.md", "notices_sha256"),
    ]:
        path = folder / name
        if folder.is_symlink() or path.is_symlink() or not path.is_file():
            raise ValueError(f"Missing or invalid dictionary file: {path}")
        with path.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != locked[key]:
                raise ValueError(f"Dictionary SHA-256 mismatch: {path}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("resources", type=Path)
    verify_dictionary(parser.parse_args().resources)

"""Check the dictionaries and their notices in an installer payload."""

import argparse
import hashlib
import re
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LOCK = ROOT / "locks/dictionary.lock.toml"
# Git tracks the conversion dictionary compressed, beside the digest of its contents.
CONVERSION_SHA256 = ROOT / "data/kanade.knd.sha256"


def conversion_digest() -> str:
    """Read the digest of the only conversion dictionary an installer may carry.

    Returns:
        64 lowercase hexadecimal digits.

    Raises:
        ValueError: The tracked file holds anything but one digest and a newline.

    """
    text = CONVERSION_SHA256.read_text(encoding="ascii")
    if not re.fullmatch(r"[0-9a-f]{64}\n", text):
        raise ValueError(f"Expected one SHA-256 and a newline in {CONVERSION_SHA256}")
    return text.rstrip("\n")


def verify_dictionary(resources: Path) -> None:
    """Verify the conversion dictionary and the pinned IPAdic release.

    Raises:
        ValueError: A file is missing, linked or has the wrong digest.

    """
    with LOCK.open("rb") as stream:
        locked = tomllib.load(stream)["dictionary"]
    folder = resources / "dict"
    for name, expected in [
        ("kanade.knd", conversion_digest()),
        ("ipadic.hsd", locked["sha256"]),
        ("THIRD_PARTY_LICENSES.md", locked["notices_sha256"]),
    ]:
        path = folder / name
        if folder.is_symlink() or path.is_symlink() or not path.is_file():
            raise ValueError(f"Missing or invalid dictionary file: {path}")
        with path.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
                raise ValueError(f"Dictionary SHA-256 mismatch: {path}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("resources", type=Path)
    verify_dictionary(parser.parse_args().resources)

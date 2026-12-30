"""Check the training machine's confirmation before publishing an installer."""

import os
import subprocess
import time
import tomllib

from bundled_model import locked_model


def verify(receipt, head, model, now):
    """Check the release target and the age of the local verification.

    Raises:
        ValueError: Confirmation is missing, stale or for different files.

    """
    expected = f"{head}:{model['sha256']}:"
    stamp = receipt.removeprefix(expected)
    if (
        stamp == receipt
        or not stamp.isascii()
        or not stamp.isdecimal()
        or len(stamp) > 12
        or not 0 <= now - int(stamp) <= 3600
    ):
        raise ValueError(
            "Repeat the Tsumugi preflight on the training machine for this commit "
            "and model before starting Release. See docs/distribution.md."
        )


def main():
    """Read the exact lock that will be packaged, including on a resumed release."""
    revision = os.environ.get("RESUME_REVISION")
    if revision:
        lock = subprocess.check_output(
            ["git", "show", f"{revision}:locks/llm.lock.toml"]
        )
        (model,) = tomllib.loads(lock.decode())["model"].values()
    else:
        model = locked_model()
    verify(
        os.environ.get("TSUMUGI_CHECK", ""),
        os.environ["GITHUB_SHA"],
        model,
        int(time.time()),
    )
    print(f"Verified Tsumugi {model['version']} / {model['sha256']}")


if __name__ == "__main__":
    main()

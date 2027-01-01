"""Run feature-specific Cargo tests and reject an empty selection."""

import argparse
import re
import subprocess
import sys
import time

SUITES = {
    "settings": [
        "-p",
        "kanade-ui",
        "--features",
        "window-tests",
        "--lib",
        "native::",
    ],
    "windows-icon": [
        "-p",
        "kanade-ui",
        "--features",
        "window-tests",
        "--test",
        "windows_icon",
    ],
    "inference": [
        "-p",
        "kanade-llm",
        "--features",
        "llama",
        "--bin",
        "kanade-llm-worker",
    ],
    "learning": [
        "-p",
        "kanade-engine",
        "--test",
        "contracts",
        "--",
        "--ignored",
        "--exact",
        "dictionary_correction_persists_after_ack_and_is_revoked_after_deletion",
    ],
}


def check(name):
    """Require a successful run with at least one test actually executed.

    Raises:
        SystemExit: Cargo failed or no tests passed.

    """
    start = time.monotonic()
    result = subprocess.run(
        ["cargo", "test", "--locked", *SUITES[name]],
        stdout=subprocess.PIPE,
        encoding="utf-8",
        check=False,
    )
    print(result.stdout, end="")
    if result.returncode:
        raise SystemExit(result.returncode)
    if not re.search(
        r"^test result: ok\. [1-9]\d* passed\b", result.stdout, re.MULTILINE
    ):
        raise SystemExit(f"{name}: no passing tests")
    print(f"{name} took {time.monotonic() - start:.2f}s including compilation")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("suite", choices=SUITES)
    args = parser.parse_args()
    check(args.suite)
    if args.suite == "settings" and sys.platform == "win32":
        check("windows-icon")

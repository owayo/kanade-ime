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
    # One of these measures how fast the worker is: run them in turn.
    "profiles": [
        "-p",
        "kanade-llm",
        "--features",
        "llama,fixture-profiles",
        "--test",
        "real_model",
        "--",
        "--ignored",
        "--test-threads",
        "1",
        "fixtures::",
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
    "bundled-dictionary": [
        "-p",
        "kanade-learn",
        "--lib",
        "--",
        "--ignored",
        "--exact",
        "service::tests::a_bundled_dictionary_records_corrections_without_a_user_copy",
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
    parser.add_argument("suites", nargs="+", choices=SUITES, metavar="suite")
    for suite in parser.parse_args().suites:
        check(suite)
        if suite == "settings" and sys.platform == "win32":
            check("windows-icon")

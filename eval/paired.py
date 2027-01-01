"""Score the same readings on two executables without giving either the answer key."""

import argparse
import hashlib
import json
import os
import random
import re
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent
BASELINE = ROOT / "paired-reference.json"


def run(executable, arguments, inputs):
    completed = subprocess.run(
        [executable, *arguments],
        input=inputs,
        encoding="utf-8",
        stdout=subprocess.PIPE,
        check=True,
    )
    return [json.loads(line) for line in completed.stdout.splitlines()]


def upstream(selection):
    """Reuse the Rust evaluator's deduplication, exclusions and source order."""
    sources = {
        name: (ROOT / "upstream" / name).read_text(encoding="utf-8").splitlines()
        for name in ("oss.tsv", "regression.tsv")
    }
    for group in selection["source_lines"]:
        targets = []
        reading = None
        for file, line_number in group:
            key, target, command = sources[file][line_number - 1].split("\t")[1:4]
            if reading not in (None, key) or command not in (
                "Conversion Match",
                "Conversion Expected",
            ):
                raise ValueError("Unexpected fixture selection")
            reading = key
            targets.append(
                target if command == "Conversion Match" else re.escape(target)
            )
        yield reading, targets


def examples(filename):
    groups = []
    dataset = []
    for line in (ROOT / filename).read_text(encoding="utf-8").splitlines():
        case = json.loads(line)
        groups.append(case["domain"])
        dataset.append((case["reading"], [re.escape(t) for t in case["accepted"]]))
    return dataset, groups


def matches(answers, value):
    return any(re.fullmatch(pattern, value) for pattern in answers)


def reference(executable, dataset):
    queries = "".join(
        json.dumps({"id": str(i), "reading": key}, ensure_ascii=False) + "\n"
        for i, (key, _) in enumerate(dataset)
    )
    header, *rows = run(
        executable, ["candidates", "--max-reading", "256", "--limit", "9"], queries
    )
    if header["mozc"]["commit"] != "0136c35782536cb43d710575c311cd4185982738":
        raise ValueError("Unexpected reference version")
    first = []
    for i, (row, (key, accepted)) in enumerate(zip(rows, dataset, strict=True)):
        if not row["ok"] or row["id"] != str(i) or row["reading"] != key:
            raise ValueError(f"Unpaired reference row {i}")
        if matches(accepted, row["top1"]):
            first.append(i)
    return first


def interval(first, old, groups):
    """Paired bootstrap of the change in percentage points, stratified by source."""
    by_source = {}
    for index, source in enumerate(groups):
        delta = int(index in first) - int(index in old)
        by_source.setdefault(source, []).append(delta)
    randomizer = random.Random(302)
    samples = sorted(
        sum(
            sum(randomizer.choices(values, k=len(values)))
            for values in by_source.values()
        )
        for _ in range(10000)
    )
    return [round(100 * samples[i] / len(groups), 2) for i in (249, 9749)]


def measure(
    dataset,
    rows,
    old,
    groups,
    development=None,
    *,
    confidence=interval,
    previous_misses=None,
    previous_top9_misses=None,
):
    if not dataset or len(groups) != len(dataset):
        raise ValueError("Missing groups or empty dataset")
    first = set()
    top_nine = set()
    for i, ((_, accepted), result) in enumerate(zip(dataset, rows, strict=True)):
        if result.get("truncated", True) or not result["candidates"]:
            raise ValueError(f"Incomplete Rust response on row {i}")
        choices = result["candidates"]
        if matches(accepted, choices[0]["value"]):
            first.add(i)
        if any(matches(accepted, c["value"]) for c in choices[:9]):
            top_nine.add(i)
    result = {
        "cases": len(rows),
        "reference": len(old),
        "rust": len(first),
        "rust_top9": len(top_nine),
        "improved": len(first - old),
        "regressed": len(old - first),
        "delta_pp_95": confidence(first, old, groups),
        "gained_rows": sorted(i + 1 for i in first - old),
        "lost_rows": sorted(i + 1 for i in old - first),
    }

    # New wins cannot compensate for losing a previously correct row.
    for key, missed, correct in (
        ("rust_lost_rows", previous_misses, first),
        ("rust_lost_top9_rows", previous_top9_misses, top_nine),
    ):
        if missed is None:
            continue
        indices = set(range(1, len(dataset) + 1))
        if missed != sorted(set(missed)) or not indices.issuperset(missed):
            raise ValueError("Invalid Rust baseline rows")
        result[key] = sorted(indices - set(missed) - {i + 1 for i in correct})
    if development is not None:
        for key, ids in [
            ("development", development),
            ("validation", set(range(len(rows))) - development),
        ]:
            result[key] = {
                "cases": len(ids),
                "reference": len(old & ids),
                "rust": len(first & ids),
            }
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("evaluator", type=Path)
    parser.add_argument(
        "--reference",
        type=Path,
        help="Verify the recorded counts with the original executable",
    )
    parser.add_argument(
        "--check", action="store_true", help="Require improvement on all collections"
    )
    args = parser.parse_args()
    # Cargo normally supplies this to the executable. Use the same release dictionary in CI.
    os.environ["KANADE_WORKSPACE_ROOT"] = str(ROOT.parent)
    os.environ.pop("KANADE_RUST_DICTIONARY", None)
    selection = json.loads(
        subprocess.check_output(
            [args.evaluator, "compare-core", "--upstream"], encoding="utf-8"
        )
    )["selection"]
    baseline = json.loads(BASELINE.read_text(encoding="utf-8"))
    thresholds = {
        "upstream": (264, 332),
        "independent": (120, 130),
        "held_out": (100, 119),
        "everyday": (479, 594),
        "topics": (920, 1171),
    }
    datasets = {
        "upstream": (
            list(upstream(selection)),
            [group[0][0] for group in selection["source_lines"]],
        ),
        "independent": examples("independent-kana.jsonl"),
        "held_out": examples("held-out-kana.jsonl"),
        "everyday": examples("everyday-kana.jsonl"),
        "topics": examples("topics-kana.jsonl"),
    }
    groups = datasets["independent"][1]
    # This split was made after measuring the initial aggregate, before
    # inspecting individual examples. Keep six of each domain for validation.
    development = set()
    for start in range(0, 132, 12):
        if len(set(groups[start : start + 12])) != 1:
            raise ValueError("Unexpected domain order")
        development.update(
            random.Random(start + 304).sample(range(start, start + 12), 6)
        )
    regressions = []
    for name, (dataset, domains) in datasets.items():
        digest = hashlib.sha256(
            json.dumps(dataset, ensure_ascii=False).encode()
        ).hexdigest()
        if baseline[name]["sha256"] != digest:
            raise ValueError(f"Changed {name} dataset")
        old = baseline[name]["first"]
        if old != sorted(set(old)) or not all(0 <= i < len(dataset) for i in old):
            raise ValueError("Invalid reference indices")
        if len(domains) != len(dataset):
            raise ValueError("Unpaired groups")
        if args.reference and reference(args.reference, dataset) != old:
            raise ValueError(f"Reference output changed for {name}")
        rows = run(
            args.evaluator,
            ["convert-core", "--kana", "--limit", "9"],
            "".join(key + "\n" for key, _ in dataset),
        )
        score = measure(
            dataset,
            rows,
            set(old),
            domains,
            development if name == "independent" else None,
            previous_misses=baseline[name]["rust_missed_rows"],
            previous_top9_misses=baseline[name]["rust_missed_top9_rows"],
        )
        print(json.dumps({name: score}))
        minimum, nine = thresholds[name]
        if (
            score["rust_lost_rows"]
            or score["rust_lost_top9_rows"]
            or score["rust"] < minimum
            or score["rust"] <= len(old)
            or score["rust_top9"] < nine
        ):
            regressions.append(name)
    if args.check and regressions:
        raise SystemExit("Below paired baseline on " + ", ".join(regressions))


if __name__ == "__main__":
    main()

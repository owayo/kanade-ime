"""Compare conversions of readings extracted from fixed, public UD text."""

import argparse
import hashlib
import json
import os
import random
import re
import subprocess
from pathlib import Path

import paired

BASELINE = paired.ROOT / "corpus-reference.json"
KATAKANA = str.maketrans({c: c - 96 for c in range(ord("ァ"), ord("ヶ") + 1)})


def fragments(text):
    for line_number, line in enumerate(text.splitlines()):
        if line.startswith("# text = "):
            for fragment in re.findall("[一-龯々ぁ-ゖァ-ヶー]+", line[9:]):
                if re.search("[一-龯]", fragment):
                    yield line_number, fragment


def examples(parts, readings):
    dataset, groups = [], []
    seen = set()
    for (sentence, surface), yomi in zip(parts, readings, strict=True):
        key = yomi.translate(KATAKANA)
        if re.fullmatch("[ぁ-ゔー]{5,48}", key) and key not in seen:
            seen.add(key)
            dataset.append((key, [re.escape(surface)]))
            groups.append(sentence)
    return dataset, groups


def sentence_interval(first, old, groups):
    # Keep fragments of the same source sentence together when resampling.
    totals = {}
    for i, sentence in enumerate(groups):
        count, delta = totals.get(sentence, (0, 0))
        totals[sentence] = count + 1, delta + (i in first) - (i in old)
    values = list(totals.values())
    randomizer = random.Random(302)
    samples = []
    for _ in range(10000):
        draw = randomizer.choices(values, k=len(values))
        size, change = zip(*draw, strict=True)
        samples.append(100 * sum(change) / sum(size))
    samples.sort()
    return [round(samples[i], 2) for i in (249, 9749)]


def compare(path, baseline, evaluator, reference):
    content = path.read_bytes()
    if hashlib.sha256(content).hexdigest() != baseline["file_sha256"]:
        raise ValueError(f"Unexpected corpus revision for {path.name}")
    parts = list(fragments(content.decode("utf-8")))
    yomi = subprocess.run(
        ["mecab", "-Oyomi"],
        input="".join(surface + "\n" for _, surface in parts),
        encoding="utf-8",
        stdout=subprocess.PIPE,
        check=True,
    )
    dataset, groups = examples(parts, yomi.stdout.splitlines())
    key = hashlib.sha256(json.dumps(dataset, ensure_ascii=False).encode()).hexdigest()
    if key != baseline["examples_sha256"]:
        raise ValueError(f"Different readings for {path.name}. Check MeCab and IPAdic.")
    first = baseline["first"]
    if first != sorted(set(first)) or not all(0 <= i < len(dataset) for i in first):
        raise ValueError("Invalid reference indices")
    if reference and paired.reference(reference, dataset) != first:
        raise ValueError(f"Reference output changed for {path.name}")
    rows = paired.run(
        evaluator,
        ["convert-core", "--kana", "--limit", "9"],
        "".join(key + "\n" for key, _ in dataset),
    )
    result = paired.measure(
        dataset, rows, set(first), groups, confidence=sentence_interval
    )
    result["sentences"] = len(set(groups))
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("evaluator", type=Path)
    parser.add_argument(
        "directory", type=Path, help="Directory with the three .conllu files"
    )
    parser.add_argument("--reference", type=Path, help="Optional original evaluator")
    parser.add_argument(
        "--check",
        action="store_true",
        help="Require more first choices than the reference",
    )
    args = parser.parse_args()
    os.environ["KANADE_WORKSPACE_ROOT"] = str(paired.ROOT.parent)
    os.environ.pop("KANADE_RUST_DICTIONARY", None)
    failures = []
    for name, baseline in json.loads(BASELINE.read_text(encoding="utf-8")).items():
        result = compare(
            args.directory / name, baseline, args.evaluator, args.reference
        )
        print(json.dumps({name: result}))
        if result["rust"] <= result["reference"]:
            failures.append(name)
    if args.check and failures:
        raise SystemExit("No improvement on " + ", ".join(failures))


if __name__ == "__main__":
    main()

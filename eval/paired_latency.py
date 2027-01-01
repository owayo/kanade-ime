"""Compare two signed macOS apps using the same private synthetic input session."""

import argparse
import json
from pathlib import Path
import statistics
import subprocess


ROOT = Path(__file__).resolve().parent.parent
DATASET = "eval/input-regression.jsonl"
EVENTS = {"typing_ns": 99660, "space_ns": 10032, "enter_ns": 10032}
PERCENTILES = ("p50", "p95", "p99")


def validate(backend, header, metrics):
    if header["backend"] != backend or metrics["dataset"] != DATASET:
        raise ValueError("Unexpected engine or dataset")
    if metrics["conversions"] != EVENTS["space_ns"] or header["connected_ms"] < 0:
        raise ValueError("Incomplete session")
    if not 0 <= metrics["display_correct"] <= metrics["page_correct"] <= metrics["conversions"]:
        raise ValueError("Invalid correctness counts")
    for key, expected in EVENTS.items():
        item = metrics[key]
        times = [item[field] for field in PERCENTILES]
        if item["count"] != expected or times[0] <= 0 or times != sorted(times):
            raise ValueError(f"Inconsistent sample for {key}")
    return {
        "connected_ms": header["connected_ms"],
        "display_correct": metrics["display_correct"],
        "page_correct": metrics["page_correct"],
        **{key: {p: metrics[key][p] for p in PERCENTILES} for key in EVENTS},
    }


def session(app, backend):
    binary = app.resolve() / "Contents/MacOS/kanade-eval"
    command = [binary, "core-session", "--bench"]
    if backend == "mozc":
        command.append("--mozc")
    output = subprocess.check_output(command, cwd=ROOT, encoding="utf-8", timeout=300)
    header, metrics = map(json.loads, output.splitlines())
    return validate(backend, header, metrics)


def summarize(pairs):
    report = {"pairs": len(pairs), "events_per_backend": {
        k.removesuffix("_ns"): n * len(pairs) for k, n in EVENTS.items()
    }}
    for backend in ("mozc", "rust"):
        data = [pair[backend] for pair in pairs]
        report[backend] = {
            "connected_ms": statistics.median(item["connected_ms"] for item in data),
            "conversions": len(data) * EVENTS["space_ns"],
            "display_correct": sum(item["display_correct"] for item in data),
            "page_correct": sum(item["page_correct"] for item in data),
        }
        for key in EVENTS:
            report[backend][key.removesuffix("_ns") + "_us"] = {
                p: statistics.median(item[key][p] for item in data) / 1000 for p in PERCENTILES
            }
    report["faster_rust_pairs_p99"] = {
        key.removesuffix("_ns"): sum(pair["rust"][key]["p99"] < pair["mozc"][key]["p99"]
                                     for pair in pairs)
        for key in EVENTS
    }
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust", type=Path, help="Rust-only Kanade.app")
    parser.add_argument("reference", type=Path, help="Kanade.app built from c7b8bac")
    parser.add_argument("--pairs", type=int, default=15)
    args = parser.parse_args()
    if args.pairs < 5:
        parser.error("at least five pairs are required")
    apps = {"rust": args.rust, "mozc": args.reference}
    pairs = []
    for i in range(args.pairs):
        order = ("rust", "mozc") if i % 2 == 0 else ("mozc", "rust")
        pair = {name: session(apps[name], name) for name in order}
        print(json.dumps({"pair": i + 1, **pair}), flush=True)
        pairs.append(pair)
    print(json.dumps(summarize(pairs)))


if __name__ == "__main__":
    main()

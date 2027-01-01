"""Compare the same signed client against Rust and the pinned macOS reference app."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import statistics
import subprocess
import time


ROOT = Path(__file__).resolve().parent.parent
LOADS = [(n, size) for n in (1, 8, 32) for size in ("short", "long")]
BACKENDS = ("rust", "mozc")
WORKER = "kanade-mozc-worker"
QUANTILES = ("p50", "p95", "p99")


def environment(folder, backend):
    env = os.environ.copy()
    for name in ("KANADE_USE_MOZC", "KANADE_MOZC_WORKER"):
        env.pop(name, None)
    if backend == "mozc":
        if not (folder / WORKER).is_file():
            raise ValueError("Missing reference worker")
        env.update(KANADE_USE_MOZC="1", KANADE_MOZC_WORKER=str(folder / WORKER))
    elif (folder / WORKER).exists():
        raise ValueError("Unexpected reference worker in Rust app")
    return env


def verify_processes(table, client, folder, backend):
    """Require the worker to belong to this engine, not just another running app."""
    rows = [r for line in table.splitlines() if len(r := line.split(maxsplit=2)) == 3]
    children = [(int(pid), int(ppid), Path(name)) for pid, ppid, name in rows]
    engines = [pid for pid, parent, path in children if parent == client
               and path.name == "kanade-engine" and path.resolve() == folder / "kanade-engine"]
    if len(engines) != 1:
        raise ValueError("Expected one packaged engine for the measured client")
    workers = [path.resolve() for _, parent, path in children
               if parent == engines[0] and path.name == WORKER]
    if workers != ([folder / WORKER] if backend == "mozc" else []):
        raise ValueError("Worker process does not match requested backend")


def validate(group, metrics):
    if group is None:
        if metrics["selections"] != 10_000:
            raise ValueError("Incomplete selection run")
        events = {"select": 10_000}
    else:
        if (metrics["clients"], metrics["length"]) != group or metrics["conversions"] != 10_240:
            raise ValueError("Wrong load or conversion count")
        events = {"typing": metrics["typing_ns"]["count"], "space": 10_240, "enter": 10_240}
        low, high = (4, 9) if group[1] == "short" else (20, 40)
        if not low * 10_240 <= events["typing"] <= high * 10_240:
            raise ValueError("Unexpected typing count")
    for event, count in events.items():
        values = metrics[event + "_ns"]
        if values["count"] != count or not 0 < values["p50"] <= values["p95"] <= values["p99"]:
            raise ValueError("Invalid timing distribution")
    return events


def run_client(folder, backend, flags):
    with subprocess.Popen(
        [folder / "kanade-eval", "core-session", *flags],
        cwd=ROOT, env=environment(folder, backend), stdout=subprocess.PIPE, text=True,
    ) as process:
        # A reference bundle can start either backend. Confirm the actual child
        # processes for every run. Never print the process table or input text.
        try:
            # The first launch of a freshly signed app can take longer than
            # the following runs. Allow the engine and worker to appear.
            checked = False
            interval = 0.05 if flags == ["--long-input"] else 0.25
            for _ in range(round(15 / interval)):
                time.sleep(interval)
                if process.poll() is not None:
                    break
                table = subprocess.check_output(
                    ["ps", "-ww", "-axo", "pid=,ppid=,comm="],
                    text=True, errors="replace", timeout=10,
                )
                try:
                    verify_processes(table, process.pid, folder, backend)
                except ValueError:
                    continue
                checked = True
                break
            output, _ = process.communicate(timeout=240)
        except subprocess.TimeoutExpired:
            process.kill()
            raise
        if not checked:
            raise ValueError(f"Could not confirm the {backend} engine and worker configuration")
    return process.returncode, output.splitlines()


def long_report(backend, code, lines):
    if len(lines) != 1:
        raise ValueError("Missing long input result")
    report = json.loads(lines[0])
    if (report["lines"], report["checks"], report["keystrokes"]) != (6, 1221, 7215):
        raise ValueError("Incomplete long input run")
    missed, failed, first = (report[k] for k in ("mismatches", "failed_lines", "first_mismatch_at"))
    if not (0 <= failed <= 6 and failed <= missed <= 1221):
        raise ValueError("Invalid mismatch count")
    if missed == 0:
        if code != 0 or first is not None:
            raise ValueError("Unexpected long input status")
    elif backend != "mozc" or code != 1 or not failed or first is None or not 1 <= first <= 7215:
        raise ValueError(f"{backend} long input failed")
    return report


def session(folder, backend, group):
    if group == "long-input":
        return long_report(backend, *run_client(folder, backend, ["--long-input"]))
    flags = ["--bench-selection"] if group is None else ["--bench-load", str(group[0]), group[1]]
    code, lines = run_client(folder, backend, flags)
    if code:
        raise RuntimeError(f"{backend} session failed")
    if len(lines) != (2 if group is None else 1):
        raise ValueError("Unexpected session output")
    metrics = json.loads(lines[-1])
    validate(group, metrics)
    return metrics


def summarize(rows, group):
    first = rows[0]["rust"]
    events = validate(group, first)
    result = {"group": group or "selection", "pairs": len(rows),
              "events_per_backend": {name: n * len(rows) for name, n in events.items()}}
    for backend in BACKENDS:
        data = [row[backend] for row in rows]
        for metrics in data:
            if validate(group, metrics) != events or (group and metrics["cases"] != first["cases"]):
                raise ValueError("Different cases across runs")
        result[backend] = {name + "_us": {
            p: statistics.median(metrics[name + "_ns"][p] for metrics in data) / 1000
            for p in QUANTILES
        } for name in events}
    result["faster_rust_pairs_p99"] = {
        name: sum(row["rust"][name + "_ns"]["p99"] < row["mozc"][name + "_ns"]["p99"]
                  for row in rows) for name in events
    }
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("selection", "load", "long-input"))
    parser.add_argument("rust", type=Path)
    parser.add_argument("mozc", type=Path)
    parser.add_argument("--pairs", type=int, default=5)
    args = parser.parse_args()
    if args.pairs < 5:
        parser.error("at least five pairs are required")
    folders = {name: getattr(args, name).resolve() / "Contents/MacOS" for name in BACKENDS}
    if len({hashlib.sha256((d / "kanade-eval").read_bytes()).digest() for d in folders.values()}) != 1:
        parser.error("use identical copies of the signed evaluation client")
    groups = {"load": LOADS, "selection": [None], "long-input": ["long-input"]}[args.mode]
    records = {g: [] for g in groups}
    for cycle in range(args.pairs):
        for offset in range(len(groups)):
            index = (offset + cycle) % len(groups)
            group = groups[index]
            order = BACKENDS if (cycle + index) % 2 == 0 else BACKENDS[::-1]
            row = {name: session(folders[name], name, group) for name in order}
            records[group].append(row)
            print(json.dumps({"pair": cycle + 1, **row}), flush=True)
    for group, rows in records.items():
        if group != "long-input":
            print(json.dumps(summarize(rows, group)))


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Repeat headless session workloads on one Linux host and summarize their costs."""

import argparse
import json
import math
import os
from pathlib import Path
import platform
import subprocess
import sys

ROOT = Path(__file__).resolve().parent.parent
WORKLOADS = ("8", "24", "48", "long", "generated")
MODES = ("edits", "live", "capture")


def output(*cmd):
    return subprocess.check_output(cmd, cwd=ROOT, text=True).strip()


def machine():
    cpu = next(
        line.split(":", 1)[1].strip()
        for line in Path("/proc/cpuinfo").read_text().splitlines()
        if line.startswith(("model name", "Hardware"))
    )
    governor = Path("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
    return {
        "cpu": cpu,
        "affinity": sorted(os.sched_getaffinity(0)),
        "governor": governor.read_text().strip() if governor.exists() else None,
        "kernel": platform.release(),
        "arch": platform.machine(),
        "rustc": output("rustc", "-Vv"),
        "profile": "dev",
        "settings": {
            key: os.getenv(key)
            for key in ("CARGO_PROFILE_DEV_DEBUG", "CARGO_INCREMENTAL", "CARGO_BUILD_JOBS")
        },
        "sample_rate": 48000,
        "block": 256,
    }


def build():
    command = [
        "cargo", "build", "--locked", "-p", "muz-render",
        "--features", "testing", "--example", "session_cost",
        "--message-format=json-render-diagnostics",
    ]
    executable = None
    with subprocess.Popen(command, cwd=ROOT, text=True, stdout=subprocess.PIPE) as proc:
        for line in proc.stdout:
            event = json.loads(line)
            if event.get("target", {}).get("name") == "session_cost" and event.get("executable"):
                executable = event["executable"]
    if proc.returncode or not executable:
        raise SystemExit("Could not build session_cost")
    return executable


def summary(rows):
    result = {}
    for name in rows[0]:
        samples = [row[name] for row in rows]
        if name in ("frames", "blocks", "true_peak", "telemetry") or not isinstance(samples[0], (float, int)):
            if any(value != samples[0] for value in samples):
                raise ValueError(f"Non-reproducible {name}")
            result[name] = samples[0]
            continue
        samples.sort()
        n = len(samples)
        result[name] = {
            "p50": samples[math.ceil(n * 0.50) - 1],
            "p95": samples[math.ceil(n * 0.95) - 1],
            "runs": samples,
        }
    return result


def compare(base, report):
    if base["machine"] != report["machine"]:
        raise ValueError("The machine or build settings changed")
    results = []
    for workload, stats in report["measurements"].items():
        previous = base["measurements"][workload]
        for metric, current in stats.items():
            if metric in ("telemetry", "true_peak", "frames", "blocks"):
                if previous[metric] != current:
                    results.append(f"{workload} {metric} changed")
            if not metric.endswith(("_ms", "_kib", "_bytes")) and metric != "overruns":
                continue
            if metric not in previous:
                results.append(f"{workload} {metric} has no baseline")
                continue
            old = previous[metric]
            limit = old["p95"] + 2 * (old["p95"] - old["p50"])
            if current["p95"] > limit:
                results.append(f"{workload} {metric} p95 {current['p95']:.3f} > {limit:.3f}")
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--compare", type=Path)
    parser.add_argument("--fixture", choices=WORKLOADS, action="append")
    parser.add_argument("--mode", choices=MODES, action="append")
    parser.add_argument("--runs", type=int)
    args = parser.parse_args()
    if args.runs is not None and args.runs < 1:
        parser.error("--runs must be positive")
    if args.output.exists():
        parser.error("choose a new output path to keep the existing measurements")
    executable = build()
    report = {
        "machine": machine(),
        "engine": output("git", "rev-parse", "HEAD"),
        "dirty": bool(output("git", "status", "--porcelain")),
        "measurements": {},
    }
    for size in args.fixture or WORKLOADS:
        for mode in args.mode or MODES:
            count = args.runs or (20 if mode == "edits" else 5)
            print(f"{size} {mode} × {count}", file=sys.stderr, flush=True)
            rows = [json.loads(output(executable, size, mode)) for _ in range(count)]
            if mode != "edits":
                rows = [{mode: row} for row in rows]
            for key in rows[0]:
                report["measurements"][f"{size}.{key}"] = summary([row[key] for row in rows])
    if args.compare:
        report["review"] = compare(json.loads(args.compare.read_text()), report)
    with args.output.open("x") as stream:
        json.dump(report, stream, indent=2, sort_keys=True, allow_nan=False)
        stream.write("\n")
    for finding in report.get("review", []):
        print(finding, file=sys.stderr)


if __name__ == "__main__":
    main()

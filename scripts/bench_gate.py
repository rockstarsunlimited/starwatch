#!/usr/bin/env python3
"""Compare or record Criterion results.

Usage:
  bench_gate.py compare          # compares baselines `base` and `head`, exits 1 on regression
  bench_gate.py record <name>    # prints a table of medians for baseline <name>
"""
import glob
import json
import os
import sys

ROOT = os.environ.get("CRITERION_DIR", "target/criterion")
THRESHOLD = float(os.environ.get("BENCH_THRESHOLD", "15"))
# Sub-50 us deltas on idle thread CPU over a 100 ms sleep are runner scheduling noise,
# not polling regressions. Keep strict percentage gating on all other benchmarks.
IDLE_CPU_MIN_DELTA_NS = float(os.environ.get("BENCH_IDLE_CPU_MIN_DELTA_NS", "50000"))


def load(name):
    out = {}
    for path in glob.glob(f"{ROOT}/**/{name}/estimates.json", recursive=True):
        bench = os.path.relpath(os.path.dirname(os.path.dirname(path)), ROOT)
        with open(path) as handle:
            out[bench] = json.load(handle)["median"]["point_estimate"]
    return out


def fmt(ns):
    for unit, div in (("s", 1e9), ("ms", 1e6), ("us", 1e3)):
        if ns >= div:
            return f"{ns / div:.2f} {unit}"
    return f"{ns:.0f} ns"


def emit(lines):
    text = "\n".join(lines) + "\n"
    print(text)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a") as handle:
            handle.write(text)


def compare():
    base, head = load("base"), load("head")
    common = sorted(base.keys() & head.keys())
    if not common:
        print("::warning::No common benchmarks between base and head")
        return 0
    lines = [
        f"### Benchmark comparison (fails above +{THRESHOLD:g}%; `idle_cpu/*` also requires > {fmt(IDLE_CPU_MIN_DELTA_NS)} delta)",
        "",
        "| Benchmark | Base | PR | Change |",
        "|---|---|---|---|",
    ]
    failed = []
    for bench in common:
        delta = head[bench] - base[bench]
        change = delta / base[bench] * 100
        min_delta = IDLE_CPU_MIN_DELTA_NS if bench.startswith("idle_cpu/") else 0.0
        regressed = change > THRESHOLD and delta > min_delta
        if regressed:
            failed.append(bench)
        if regressed:
            flag = " FAIL"
        elif change > THRESHOLD:
            flag = " (within noise floor)"
        else:
            flag = ""
        lines.append(
            f"| `{bench}` | {fmt(base[bench])} | {fmt(head[bench])} | {change:+.1f}%{flag} |"
        )
    emit(lines)
    if failed:
        print(
            f"::error::Regression above +{THRESHOLD:g}% (and noise floor): {', '.join(failed)}"
        )
        return 1
    return 0


def record(name):
    results = load(name)
    lines = [f"### Benchmark scores for `{name}`", "", "| Benchmark | Median |", "|---|---|"]
    for bench in sorted(results):
        lines.append(f"| `{bench}` | {fmt(results[bench])} |")
    emit(lines)
    return 0


if __name__ == "__main__":
    mode = sys.argv[1] if len(sys.argv) > 1 else "compare"
    if mode == "record" and len(sys.argv) > 2:
        sys.exit(record(sys.argv[2]))
    sys.exit(compare())

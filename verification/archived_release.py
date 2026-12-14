"""Measure the production release builder on the three frozen touch inputs.

The only exchange observations are BBO prices and displayed sizes. No private
orders, fills, returns, or latency are inferred from these snapshots.
"""
import argparse
import json
import math
from pathlib import Path
import re
import statistics
import subprocess


FIELDS = ("elapsed_ns", "ordinary_rows_ns", "propagation_ns", "disposal_ns",
          "admitted_bytes", "canonical_states", "disposal_states", "table_bytes",
          "candidates_valued", "candidates_total", "positive_candidates",
          "unresolved_candidates", "poisson_steps")
IDS = ("4307086438591", "4307083483062", "4307087092328")


def parse(log):
    runs = {}
    current = None
    for line in log.splitlines():
        if "release elapsed_ns=" in line:
            if current is not None:
                raise ValueError("unpaired release")
            current = {}
            for key in FIELDS:
                current[key] = int(re.search(rf"\b{key}(?:=|: )(\d+)", line)[1])
            bounds = line.split("first_advantages: ")[1].split(", coverage_ns")[0]
            current["bounds"] = [[float(x), float(y)] for x, y in
                                 re.findall(r"Some\(\[([^,]+), ([^\]]+)\]\)", bounds)]
        elif "archive errors=" in line:
            current["errors"] = {k: float(v) for k, v in re.findall(
                r"(poisson|utility|funding_clock): ([^, }]+)", line)}
        elif "archive id=" in line:
            key = re.search(r"archive id=(\d+)", line)[1]
            current["commands"] = int(re.search(r"commands=(\d+)", line)[1])
            b = current["bounds"]
            if key in runs or len(b) != 3 or current["candidates_valued"] != len(b):
                raise ValueError("incomplete or duplicate archive input")
            if any(not math.isfinite(lo + hi) or lo > hi for lo, hi in b):
                raise ValueError("invalid interval")
            runs[key] = current
            current = None
    if current is not None or tuple(runs) != IDS:
        raise ValueError("unexpected archive coverage")
    return runs


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="exchange_connectors libtest executable")
    parser.add_argument("--samples", type=int, required=True)
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("--samples must be positive")
    readings = []
    for _ in range(args.samples):
        run = subprocess.run([args.binary.resolve(), "--exact",
                              "engine_rig::archived_touch_coverage", "--nocapture"],
                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, check=True)
        readings.append(parse(run.stdout))
    result = {}
    for key in IDS:
        rows = [r[key] for r in readings]
        medians = {k: statistics.median(r[k] for r in rows) for k in FIELDS}
        intervals = rows[0]["bounds"]
        result[key] = dict(medians=medians, bounds=intervals,
                           stable=all(r["bounds"] == intervals for r in rows),
                           crosses=sum(lo < 0 < hi for lo, hi in intervals),
                           errors=rows[0].get("errors"), commands=rows[0]["commands"],
                           elapsed_ns=[r["elapsed_ns"] for r in rows])
    print(json.dumps(result, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()

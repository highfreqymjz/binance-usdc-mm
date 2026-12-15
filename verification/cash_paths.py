"""Attribute uncertainty on the archived production operator, without trading.

Run with the exchange_connectors libtest executable. Figures are conditional
on its frozen laws. Forward probabilities are midpoint diagnostics, never
used for admission. The reported advantage is the backward production read.
"""
import argparse
import json
import math
import os
from pathlib import Path
import subprocess

from archived_release import IDS, parse


def check_pair(a, b):
    if (not all(map(math.isfinite, a + b)) or a[0] > a[1] or b[0] > b[1]
            or max(a[0], b[0]) > min(a[1], b[1])):
        raise ValueError(f"forward/backward disagreement {a} vs {b}")


def report(log):
    results = parse(log)
    for key, run in results.items():
        if run["commands"] and not any(lo > 0 for lo, _ in run["bounds"]):
            raise ValueError(f"command without a strictly positive candidate at {key}")
    cuts = [json.loads(line.removeprefix("cash_path=")) for line in log.splitlines()
            if line.startswith("cash_path=")]
    names = ("Keep", "Bid", "Ask", "Both")
    if len(cuts) != len(IDS) * len(names):
        raise ValueError("expected one cut for each archive and action")
    out = {}
    for i, key in enumerate(IDS):
        rows = out[key] = {}
        for j, name in enumerate(names):
            item = cuts[i * len(names) + j]
            if item["plan"] != j or item["cut"] != 0 or item["tv"] != 0:
                raise ValueError("unexpected stage order or uncertain input mass")
            for moment in ("cash", "second"):
                check_pair(item[moment], item["backward_" + moment])
            groups = item["groups"]
            total = math.fsum(g["mass"] for g in groups.values())
            if not math.isclose(total, 1, abs_tol=item["omitted"]):
                raise ValueError(f"lost probability at {key} {name}")
            def width(prefix):
                return math.fsum(g["remaining_cash_width"] for group, g in groups.items()
                                 if group.startswith(prefix)) / item["wealth"]
            lower, upper = item["cash"]
            if not math.isclose(width(""), (upper - lower) / item["wealth"],
                                rel_tol=1e-7, abs_tol=1e-13):
                raise ValueError(f"unattributed mean width at {key} {name}")
            prefix = math.fsum(g["prefix_cash"] for g in groups.values())
            rows[name] = {
                "advantage": results[key]["bounds"][j - 1] if j else [0, 0],
                "prefix_cash": prefix, "exit_width_over_wealth": width("exit/"),
                "terminal_width_over_wealth": width("T/"),
                "remaining_second_width": math.fsum(g["remaining_second_width"] for g in groups.values()),
                "second_cross_width": math.fsum(g["second_cross_width"] for g in groups.values()),
                "cut_error_maxima": results[key]["errors"],
                "largest_bucket": max(groups, key=lambda g: groups[g]["remaining_cash_width"]),
                "detail": item,
            }
    return out


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("binary", type=Path)
    cli.add_argument("--exit-costs", action="store_true",
                     help="audit the nonzero protective Taker fee fixture")
    args = cli.parse_args()
    case = "archived_exit_costs" if args.exit_costs else "archived_touch_coverage"
    run = subprocess.run([args.binary.resolve(), "--exact", "engine_rig::" + case,
                          "--nocapture"], env={**os.environ, "VTS_CASH_PATH_AUDIT": "1"},
                         stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, check=True)
    rates = [int(line.split("archive taker millibp=")[1]) for line in run.stdout.splitlines()
             if "archive taker millibp=" in line]
    if len(rates) != len(IDS) or any((r > 0) != args.exit_costs or r < 0 for r in rates):
        raise ValueError("missing or mismatched protective fee fixture")
    print(json.dumps(report(run.stdout), indent=2, allow_nan=False))

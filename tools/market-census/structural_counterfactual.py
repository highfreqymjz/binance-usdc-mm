#!/usr/bin/env python3
"""Structural error evidence from sim-replay counterfactual diagnostics.

Reads one or more `sim-replay --output` reports run with
`counterfactual_diagnostic` on hold-out recordings, takes each release run's
counterfactual bound (per queue world), and declares the worst over queue
worlds and recordings as the `structural` term, for
`calibrate-edge-release --declared-error`. The bound is a counterfactual
estimate on public recordings (hypothetical own orders, queue bounds
front/back), not evidence from own fills.
"""
import argparse, hashlib, json, sys


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("reports", nargs="+")
    ap.add_argument("--strategy", default="release")
    ap.add_argument("--output", required=True)
    a = ap.parse_args()
    rows, worst, release = [], None, set()
    for path in a.reports:
        raw = open(path, "rb").read()
        d = json.loads(raw)
        r = d["report"]
        release.add(r.get("release_artifact_hash"))
        for run in r["runs"]:
            c = (run.get("release") or {}).get("counterfactual")
            if run["strategy"] != a.strategy or c is None:
                continue
            row = {"report": path, "report_sha256": hashlib.sha256(raw).hexdigest(),
                   "inputs": d.get("inputs"), "queue": run["queue"],
                   "events_digest": run.get("event_digest"), **c}
            rows.append(row)
            if c.get("bound_money") is None:
                worst = float("nan")
            elif worst is None or (worst == worst and c["bound_money"] > worst):
                worst = c["bound_money"]
    if len(release) != 1:
        sys.exit("reports of more than one release")
    out = {"term": "structural", "release_artifact_hash": release.pop(), "runs": rows,
           "description": "counterfactual, queue bounds front/back, no own fills: one-review "
                          "residual of post candidates on hold-out recordings, 60 s block "
                          "circular bootstrap 97.5 % upper quantile, worst queue world, "
                          "times horizon / mean review interval",
           "command": sys.argv}
    if worst is None or worst != worst or not worst > 0:
        out["declarable"] = False
        out["missing"] = "a run without a positive counterfactual bound"
    else:
        out["bound_money"] = worst
    json.dump(out, open(a.output, "w"), indent=1)
    print(json.dumps({k: v for k, v in out.items() if k != "runs"}, indent=1))


if __name__ == "__main__":
    main()

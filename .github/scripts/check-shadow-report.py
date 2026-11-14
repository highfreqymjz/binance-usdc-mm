#!/usr/bin/env python3
"""Checks of the Linux shadow smoke (.github/workflows/linux-shadow.yml).

usage: check-shadow-report.py SUMMARY_JSON RUN_DIR

SUMMARY_JSON is what deploy/bin/mm-report.py --bin exchange-offline wrote for RUN_DIR after two
runs of the public shadow service under systemd: a first run, a clean stop, a
resume and a second clean stop. Prints what it looked at; exits 1 on the first
expectation that does not hold. Standard library only; reads two files.
"""
import json
import os
import sys


def main(argv):
    if len(argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    with open(argv[1]) as f:
        s = json.load(f)
    run = argv[2]
    failures = []

    def expect(what, ok, seen):
        print("%s %-52s %s" % ("ok  " if ok else "FAIL", what, seen))
        if not ok:
            failures.append(what)

    v = s["verdict"]
    expect("mm-report verdict is healthy", v["status"] == "healthy", v)
    r = s["runlog"]
    expect("two processes, both exited cleanly", r["processes"] == 2 and r["exits"] == {"process_exit_clean": 2},
           {"processes": r["processes"], "exits": r["exits"]})
    expect("the second start resumed after a clean stop", r["resumes"] == {"resume_after_clean_stop": 1}, r["resumes"])
    expect("every process connected, none reconnected", r["connections"] == 2 and not r["disconnects"],
           {"connections": r["connections"], "disconnects": r["disconnects"]})
    expect("no overload, clock jump or failed checkpoint",
           not r["overloads"] and not r["clock_jumps"] and not r["checkpoints"]["failed"],
           {"overloads": r["overloads"], "clock_jumps": r["clock_jumps"], "checkpoints": r["checkpoints"]})
    lag = r.get("ingress_lag") or {}
    expect("market records were ingested", lag.get("records", 0) > 0, lag)
    a = s["alerts"]
    expect("only the two expected halts alerted", a["unexpected"] == 0 and a["unreadable_lines"] == 0, a["by_kind_reason"])
    last = s.get("last_report") or {}
    expect("the last run stopped cleanly without shedding", last.get("clean_shutdown") is True
           and not last.get("shed_records") and not last.get("failures") and not last.get("repaired_tails"), last)
    run_cfg = s["run"]
    expect("the run is public read-only", run_cfg.get("private") is False and run_cfg.get("execution") is False, run_cfg)
    for name in ("wal_verify", "evidence_report"):
        t = s.get(name) or {}
        expect("%s ran and succeeded" % name, t.get("exit_code") == 0 and isinstance(t.get("report"), dict),
               {"exit_code": t.get("exit_code"), "stderr_tail": (t.get("stderr_tail") or "")[-300:]})
    w = (s.get("wal_verify") or {}).get("report") or {}
    expect("the core WAL is resumable and consistent", w.get("resumable") is True and w.get("consistent") is True,
           {k: w.get(k) for k in ("head_sequence", "resumable", "consistent", "state_version")})
    e = (s.get("evidence_report") or {}).get("report") or {}
    chain = e.get("chain") or {}
    expect("the evidence hash chain verifies", chain.get("verified") is True, chain)
    book = e.get("book") or {}
    expect("the book sequence has no gap", book.get("gaps") == 0, book)
    for leftover in ("compliance_halt.json", "quarantine"):
        expect("no %s in the run directory" % leftover, not os.path.exists(os.path.join(run, leftover)), run)
    print()
    print("ingress lag: %s" % json.dumps(lag))
    print("storage: %s" % json.dumps(s.get("storage")))
    if failures:
        print("\n%d expectation(s) failed: %s" % (len(failures), "; ".join(failures)), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))

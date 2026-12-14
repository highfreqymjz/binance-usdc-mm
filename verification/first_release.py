"""Measure the offline production-path fixture. Never starts a trading daemon.

Linux mode requires a fresh cgroup v2 with two allowed CPUs and no swap.
An explicit --diagnostic run can measure other machines. Neither mode
proves WAL recovery, watchdog deadlines or real market performance.
"""
import argparse
import json
import math
import os
from pathlib import Path
import re
import resource
import subprocess
import sys
import time

CASE = "engine_rig::tests::first_rolling_release_prices_both_legs_and_the_pair_at_the_live_cut"
LIMIT = 1_899_999_232


def isolated_group():
    if sys.platform != "linux":
        raise SystemExit("Requires Linux cgroup v2. Use --diagnostic for unisolated measurements.")
    root = Path("/sys/fs/cgroup")
    line = next(x for x in Path("/proc/self/cgroup").read_text().splitlines() if x.startswith("0::"))
    group = root / line[3:].lstrip("/")
    if not (group / "cgroup.procs").exists():
        group = root
    if str(os.getpid()) not in (group / "cgroup.procs").read_text().splitlines():
        raise SystemExit("Cannot establish cgroup membership")
    quota, period = (group / "cpu.max").read_text().split()
    if (len(os.sched_getaffinity(0)) != 2 or quota == "max" or int(quota) != 2 * int(period)
            or (group / "memory.max").read_text().strip() != str(LIMIT)
            or (group / "memory.swap.max").read_text().strip() != "0"):
        raise SystemExit("Expected two CPUs, 200% quota, 1899999232 bytes, no swap")
    return group


def measure(binary, closed_loop, wall_clock):
    case = "engine_rig::tests::busy_flow_reconciles_and_requotes" if closed_loop else CASE
    env = os.environ.copy()
    env.pop("MM_TEST_WALL_CLOCK", None)
    if wall_clock:
        env["MM_TEST_WALL_CLOCK"] = "1"
    started = time.monotonic_ns()
    run = subprocess.run([binary, "--exact", case, "--nocapture", "--test-threads=1"],
                         env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    wall_ns = time.monotonic_ns() - started
    if run.returncode or "1 passed; 0 failed" not in run.stdout:
        raise SystemExit(run.stdout)
    if closed_loop:
        metrics = {"process_wall_ns": wall_ns}
        for key in ("elapsed_ns", "admitted_bytes", "positive_candidates", "unresolved_candidates",
                    "encode_ns", "install_commit_ns", "decision_compute_ns", "decision_commit_ns", "attempts_ns",
                    "attempt_stage_ns", "attempt_wait_ns", "attempt_write_sync_ns", "attempt_sync_count",
                    "exposure_ns", "ordinary_rows_ns", "propagation_ns", "disposal_ns", "coverage_ns"):
            values = re.findall(r"\b" + key + r"(?:=|: )(\d+)", run.stdout)
            if len(values) != 2:
                raise SystemExit(f"expected two releases for {key}: {values}")
            metrics.update(zip(("first_" + key, "refill_" + key), map(int, values)))
        if wall_clock:
            for key in ("first_through_send_ns", "refill_through_send_ns"):
                sample = re.search(r"\b" + key + r"=(\d+)", run.stdout)
                if not sample or int(sample[1]) <= 0:
                    raise SystemExit(f"no elapsed-clock evidence for {key}")
                metrics[key] = int(sample[1])
        if min(metrics["first_positive_candidates"], metrics["refill_positive_candidates"]) < 1:
            raise SystemExit("missing positive release")
        return metrics

    def read(key):
        return int(re.search(r"\b" + key + r"(?:=|: )(\d+)", run.stdout)[1])
    metrics = {k: read(k) for k in ("elapsed_ns", "fixture_install_ns", "decision_scan_ns",
                                 "admitted_bytes", "table_bytes", "canonical_states",
                                 "domain", "valued", "pairs", "positive_candidates",
                                 "unresolved_candidates")}
    if metrics["positive_candidates"] or metrics["unresolved_candidates"] != 3:
        raise SystemExit("cold control changed; inspect advantage bounds")
    return {**metrics, "process_wall_ns": wall_ns}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--samples", type=int, default=100)
    parser.add_argument("--diagnostic", action="store_true")
    parser.add_argument("--closed-loop", action="store_true", help="synthetic high-flow two-release accounting scenario")
    parser.add_argument("--wall-clock", action="store_true", help="advance the simulated cut during solve, commit and send")
    parser.add_argument("--async-attempt", action="store_true", help="stage both attempts and verify the durable prefix")
    args = parser.parse_args()
    os.environ.pop("MM_TEST_ASYNC_ATTEMPT", None)
    if args.async_attempt:
        if not args.closed_loop:
            parser.error("--async-attempt requires --closed-loop")
        os.environ["MM_TEST_ASYNC_ATTEMPT"] = "1"
    if args.wall_clock and not args.closed_loop:
        parser.error("--wall-clock requires --closed-loop")
    if args.samples < 1:
        parser.error("samples must be positive")
    group = None if args.diagnostic else isolated_group()
    samples = [measure(args.binary.resolve(), args.closed_loop, args.wall_clock) for _ in range(args.samples)]
    summary = {"async_attempt": "MM_TEST_ASYNC_ATTEMPT" in os.environ, "wall_clock": args.wall_clock, "case": "synthetic loop" if args.closed_loop else "cold", "mode": "unisolated diagnostic" if group is None else "isolated fixture",
               "samples": len(samples), "peak_child_rss_bytes": resource.getrusage(
                   resource.RUSAGE_CHILDREN).ru_maxrss * (1 if sys.platform == "darwin" else 1024)}
    for key in samples[0]:
        xs = sorted(s[key] for s in samples)
        summary[key] = {f"p{p}": xs[math.ceil(len(xs)*p/100)-1] for p in (50, 99, 100)}
    if group:
        summary["memory_peak_bytes"] = int((group / "memory.peak").read_text())
        events = dict(line.split() for line in (group / "memory.events").read_text().splitlines())
        if int(events["oom"]) or int(events["oom_kill"]):
            raise SystemExit(f"OOM observed: {events}")
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()

"""Observe Shadow on Linux or compare two saved observation reports locally."""
import argparse
import datetime
import hashlib
import json
from pathlib import Path
import re
import socket
import struct
import subprocess
import sys
import time


def snapshot(path, binary, group):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(3)
        client.connect(str(path))
        pid, _, _ = struct.unpack("3i", client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        process = Path("/proc") / str(pid)
        groups = (process / "cgroup").read_text().splitlines()
        if not any(line.split(":", 2)[-1] == group for line in groups):
            raise ValueError("status socket peer is outside the Shadow unit")
        if not (process / "exe").samefile(binary):
            raise ValueError("running Shadow executable differs from selected release")
        client.sendall(b'{"kind":"get_status"}\n')
        with client.makefile("rb") as reader:
            raw = reader.readline(4 * 1024 * 1024)
        if not raw.endswith(b"\n"):
            raise ValueError("incomplete or oversized status reply")
        reply = json.loads(raw)
        if reply.get("ok") is not True:
            raise ValueError(reply.get("error", "status unavailable"))
        return pid, reply["published_ns"], reply["status"], reply["runtime"]


def counter_delta(first, last):
    keys = first.keys() | last.keys()
    changes = {key: last.get(key, 0) - first.get(key, 0) for key in sorted(keys)}
    if any(change < 0 for change in changes.values()):
        raise ValueError("runtime counter went backwards during observation")
    return changes


def ratio(count, total):
    return count / total if total else None


def window_metrics(first, last, elapsed_ns, lags):
    counters = ("ingress_records", "shed_records", "decision_opportunities",
                "started_evaluations", "superseded_snapshots", "runlog_dropped_records")
    runtime = counter_delta({key: first[key] for key in counters},
                            {key: last[key] for key in counters})
    start_shadow, end_shadow = first["shadow"], last["shadow"]
    if start_shadow is None or end_shadow is None:
        raise ValueError("peer did not publish Shadow evaluation counters")
    blockers = counter_delta(start_shadow["first_blockers"], end_shadow["first_blockers"])
    shadow = counter_delta(
        {key: value for key, value in start_shadow.items() if key != "first_blockers"},
        {key: value for key, value in end_shadow.items() if key != "first_blockers"},
    )
    seconds = elapsed_ns / 1_000_000_000
    lag_samples = [lag for lag in lags if lag is not None]
    midpoint = len(lag_samples) // 2
    lag_change = None
    if midpoint:
        early, late = lag_samples[:midpoint], lag_samples[-midpoint:]
        lag_change = round(sum(late) / midpoint - sum(early) / midpoint)
    return {
        **runtime,
        **shadow,
        "elapsed_seconds": seconds,
        "ingress_per_second": runtime["ingress_records"] / seconds,
        "completed_evaluations_per_second": shadow["completed"] / seconds,
        "sampled_ingress_lag_ns": {
            "samples": len(lag_samples),
            "maximum": max(lag_samples, default=None),
            "late_minus_early_mean": lag_change,
        },
        "first_blockers": {key: count for key, count in blockers.items() if count},
        "represented_comparison_ratio": ratio(
            shadow["represented_comparisons"], shadow["checked_post_decisions"]),
        "conditional_represented_comparison_ratio": ratio(
            shadow["conditional_represented_comparisons"],
            shadow["conditional_checked_post_decisions"]),
        "conditioned_maker_comparison_ratio": ratio(
            shadow["conditioned_maker_comparisons"], shadow["checked_post_decisions"]),
        "calibrated_profit_comparison_ratio": ratio(
            shadow["calibrated_profit_comparisons"], shadow["checked_post_decisions"]),
        "loss_limit_comparison_ratio": ratio(
            shadow["loss_limit_comparisons"], shadow["checked_post_decisions"]),
        "qualified_comparison_ratio": ratio(
            shadow["qualified_comparisons"], shadow["checked_post_decisions"]),
        "qualified_operating_strategy_ratio": ratio(
            shadow["qualified_operating_strategies"], shadow["checked_post_decisions"]),
    }


def compare_windows(previous, report):
    if previous["unit"] != report["unit"] or previous["window_seconds"] != report["window_seconds"]:
        raise ValueError("comparison requires the same unit and requested window length")
    if previous["measurement_schema"] != report["measurement_schema"]:
        raise ValueError("comparison requires the same measurement schema")
    old, new = previous.get("metrics", {}), report.get("metrics", {})
    keys = ("ingress_per_second", "completed_evaluations_per_second",
            "shed_records", "superseded_snapshots", "runlog_dropped_records",
            "represented_comparison_ratio", "conditional_represented_comparison_ratio",
            "conditioned_maker_comparison_ratio", "calibrated_profit_comparison_ratio",
            "loss_limit_comparison_ratio",
            "qualified_comparison_ratio", "qualified_operating_strategy_ratio")
    changes = {}
    for key in keys:
        before, after = old.get(key), new.get(key)
        changes[key] = None if before is None or after is None else after - before
    old_blockers, new_blockers = old.get("first_blockers"), new.get("first_blockers")
    blocker_changes = None
    if old_blockers is not None and new_blockers is not None:
        blocker_changes = {
            key: new_blockers.get(key, 0) - old_blockers.get(key, 0)
            for key in sorted(old_blockers.keys() | new_blockers.keys())
        }
    return {
        "previous_release": previous.get("release"),
        "current_release": report.get("release"),
        "previous_observation": {"result": previous["result"], "reason": previous.get("reason")},
        "current_observation": {"result": report["result"], "reason": report.get("reason")},
        "changes": changes,
        "first_blocker_count_changes": blocker_changes,
    }


def decision_evidence(status):
    decision = status.get("last_decision_error_report")
    if decision is None:
        return None
    comparison = decision.get("root_comparison") or {}
    candidates = comparison.get("candidates")
    fields = (
        "action", "continuation_sha256", "review_seconds", "modeled_maker_notional",
        "represented_maker_notional", "conditioned_maker_notional",
        "represented_wealth_change", "represented_operating_wealth_change",
        "represented_operating_profit_margin", "represented_adjusted_profit_margin",
        "represented_delta", "numerical_delta",
        "qualified_delta", "calibration_error", "represented_loss_touch",
        "conditioned_loss_touch", "represented_path_risk", "same_policy_path_risk",
        "prefix_risk_refusal",
    )
    readiness = status.get("last_action_readiness")
    checked_ns = readiness["checked_ns"] if readiness is not None else None
    expires_ns = readiness["expires_ns"] if readiness is not None else None
    snapshot_ns = status["snapshot_ns"]
    gates = ("observation", "belief", "value", "action", "path_risk", "authorized")
    values = None
    if candidates is not None:
        values = []
        for candidate in candidates:
            row = {field: candidate.get(field) for field in fields}
            commands = candidate["plan"]["commands"]
            row["commands"] = [next(iter(command["action"])) for command in commands]
            values.append(row)
    return {
        "checked_ns": checked_ns,
        "expires_ns": expires_ns,
        "snapshot_ns": snapshot_ns,
        "age_at_snapshot_ns": None if checked_ns is None else snapshot_ns - checked_ns,
        "expired_at_snapshot": None if expires_ns is None else snapshot_ns >= expires_ns,
        "fact_watermark_hash": None if readiness is None else readiness["fact_watermark_hash"],
        "readiness_gates": None if readiness is None else {gate: readiness[gate] for gate in gates},
        "risk_increasing": None if readiness is None else readiness["risk_increasing"],
        "identification": None if readiness is None else readiness.get("identification", False),
        "policy_sha256": comparison.get("policy_sha256"),
        "baseline": comparison.get("baseline"),
        "public_shadow_candidate": comparison.get("public_shadow_candidate"),
        "booked_operating_wealth_change_18": comparison.get("booked_operating_wealth_change_18"),
        "posterior_budget": comparison.get("posterior_budget"),
        "candidates": values,
        "omissions": decision["omissions"],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("instance", nargs="?")
    parser.add_argument("--expected-release")
    parser.add_argument("--compare", type=Path, help="previous JSON report from the same unit")
    parser.add_argument(
        "--compare-reports", nargs=2, type=Path, metavar=("PREVIOUS", "CURRENT"),
        help="compare two saved reports without contacting the target",
    )
    parser.add_argument("--require-qualified-comparison", action="store_true")
    parser.add_argument("--seconds", type=int, help="observation window in seconds (default: 20)")
    args = parser.parse_args()
    if args.compare_reports is not None:
        if (args.instance or args.expected_release or args.compare
                or args.require_qualified_comparison or args.seconds is not None):
            parser.error("--compare-reports takes only the two report paths")
        try:
            previous, current = (json.loads(path.read_text()) for path in args.compare_reports)
            comparison = compare_windows(previous, current)
        except (OSError, ValueError, KeyError, TypeError) as error:
            parser.exit(1, f"cannot compare Shadow reports: {error}\n")
        print(json.dumps(comparison, ensure_ascii=False))
        return 0
    seconds = 20 if args.seconds is None else args.seconds
    if not args.instance or not re.fullmatch(r"[a-zA-Z0-9_][a-zA-Z0-9_.-]*", args.instance) or seconds < 1:
        parser.error("invalid instance or observation window")
    unit = "mm-shadow@" + args.instance + ".service"
    report = {
        "unit": unit,
        "utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "window_seconds": seconds,
        "measurement_schema": "shadow-keep-post-v4",
    }
    try:
        release = Path("/opt/mm/current").resolve(strict=True)
        manifest = (release / "manifest.json").read_bytes()
        if hashlib.sha256(manifest).hexdigest() != release.name:
            raise ValueError("selected release manifest digest mismatch")
        manifest_data = json.loads(manifest)
        report.update(release=release.name, source_commit=manifest_data["source_commit"])
        if args.expected_release and release.name != args.expected_release:
            raise ValueError("selected release differs from deployment")
        binary_name = "bin/exchange-connectors"
        binary = release / binary_name
        binary_digest = hashlib.sha256()
        with binary.open("rb") as stream:
            for block in iter(lambda: stream.read(1024 * 1024), b""):
                binary_digest.update(block)
        binary_sha256 = binary_digest.hexdigest()
        if binary_sha256 != manifest_data["files"][binary_name]:
            raise ValueError("selected Shadow executable digest differs from release manifest")
        report["binary_sha256"] = binary_sha256
        group = subprocess.check_output(["systemctl", "show", unit, "-p", "ControlGroup", "--value"],
                                        text=True, timeout=5).strip()
        if not group.startswith("/") or group == "/":
            raise ValueError("Shadow unit has no running cgroup")
        path = Path("/var/lib/mm") / args.instance / "status.sock"
        deadline = time.monotonic() + seconds
        first = None
        lags = []
        last_publication = None
        last_ingress_records = None
        model_hashes = set()
        last_status = None
        while True:
            try:
                pid, published_ns, status, runtime = snapshot(path, binary, group)
                if last_publication is not None and published_ns < last_publication:
                    raise RuntimeError("status publication clock went backwards")
                if runtime["ingress_records"] != last_ingress_records:
                    lags.append(runtime["last_ingress_lag_ns"])
                    last_ingress_records = runtime["ingress_records"]
                last_publication = published_ns
                seq = status["sequence"]
                model_hash = status.get("continuous_model_hash")
                if model_hash is not None:
                    model_hashes.add(model_hash)
                if first is None:
                    first = (pid, seq, published_ns, runtime)
                    report["first_sequence"] = seq
                    report["first_book"] = [status["book_epoch"], status["book_sequence"]]
                if pid != first[0] or seq < report.get("last_sequence", first[1]):
                    raise RuntimeError("Shadow restarted or sequence went backwards during observation")
                decision = status.get("last_decision_error_report") or {}
                report.update(pid=pid, last_sequence=seq, book_valid=status["book_valid"],
                              chosen_candidate=decision.get("chosen_candidate"),
                              model_hash=status.get("continuous_model_hash"),
                              model_version=status.get("model_version"), model_fault=status.get("model_fault"),
                              model_unavailable=status.get("model_unavailable"),
                              missing_public_sources=status.get("missing_public_sources"),
                              halt_reasons=status.get("halt_reasons"),
                              readiness=status.get("readiness_disposition"))
                report["last_book"] = [status["book_epoch"], status["book_sequence"]]
                report.pop("sample_error", None)
                last_status = status
            except (OSError, ValueError) as error:
                report.setdefault("first_sample_error", str(error))
                report["sample_error"] = str(error)
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            time.sleep(min(1, remaining))
        if last_status is not None:
            evidence = decision_evidence(last_status)
            report["last_decision_evidence"] = evidence
            candidates = evidence["candidates"] if evidence is not None else None
            report["candidate_count"] = None if candidates is None else len(candidates)
        if Path("/opt/mm/current").resolve(strict=True) != release:
            raise ValueError("selected release changed during observation")
        if "sample_error" in report:
            raise ValueError(report["sample_error"])
        report["sampled_model_hashes"] = sorted(model_hashes)
        if last_publication <= first[2]:
            raise ValueError("no observed status publication advancement")
        report["metrics"] = window_metrics(first[3], runtime, last_publication - first[2], lags)
        metrics = report["metrics"]
        if metrics["qualified_operating_strategies"]:
            report["economic_result"] = "qualified_operating_strategy_observed"
        elif metrics["qualified_comparisons"]:
            report["economic_result"] = "qualified_comparison_observed"
        else:
            report["economic_result"] = "no_qualified_comparison_observed"
        if report["last_sequence"] <= report["first_sequence"]:
            raise ValueError("no observed fact sequence advancement")
        if report["first_book"] == report["last_book"]:
            raise ValueError("no observed public book update")
        if metrics["shed_records"]:
            raise ValueError("Shadow shed ingress records during observation")
        if not report["book_valid"] or report["missing_public_sources"]:
            raise ValueError("public book or source coverage incomplete")
        if report["model_fault"] or report["model_unavailable"] or report["model_version"] is None:
            raise ValueError("model unavailable; inspect model fields and Learner journal")
        report["result"] = "observed_progress"
        if args.require_qualified_comparison and not report["metrics"]["qualified_comparisons"]:
            raise ValueError("no Keep/Post pair with qualified Maker, profit difference and path risk")
    except (OSError, RuntimeError, ValueError, KeyError, subprocess.SubprocessError) as error:
        report.update(result="unverified", reason=str(error))
    if args.compare:
        try:
            report["comparison"] = compare_windows(json.loads(args.compare.read_text()), report)
        except (OSError, ValueError, KeyError, TypeError) as error:
            report["comparison_error"] = str(error)
            if report["result"] == "observed_progress":
                report.update(result="unverified", reason="Shadow report comparison failed")
    print(json.dumps(report, ensure_ascii=False))
    return 0 if report["result"] == "observed_progress" else 1


if __name__ == "__main__":
    sys.exit(main())

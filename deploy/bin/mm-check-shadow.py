"""Observe Shadow on Linux or compare two saved observation reports locally.

The observation reads the instance's read-only status socket for a window
and reports what the control path did in it: ingress applied and shed,
decisions taken, decisions with a chosen non-baseline action, decisions
ending Unknown, decision refusals, and the installed model and control
snapshot with its eligibility. Nothing here is a profit claim: the realized
rates of an authorized operating period come from `operating-report`.
"""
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

MEASUREMENT_SCHEMA = "shadow-control-v1"
COUNTERS = ("ingress_records", "shed_records", "runlog_dropped_records", "decisions",
            "decisions_chosen", "decisions_unknown", "decision_refusals")
RATIOS = ("chosen_ratio", "unknown_ratio", "refusal_ratio")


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


def process_config(pid, mode, config_path):
    process = Path("/proc") / str(pid)
    command = (process / "cmdline").read_bytes().split(b"\0")
    config_arg = str(config_path).encode()
    subcommand = [mode.encode(), b"--config", config_arg]
    if not any(command[i:i + len(subcommand)] == subcommand for i in range(len(command))):
        raise ValueError(f"{mode} does not use {config_path}")


def learner_identity(unit, binary, config_path):
    pid = int(subprocess.check_output(
        ["systemctl", "show", unit, "-p", "MainPID", "--value"], text=True, timeout=5,
    ))
    if pid <= 0:
        raise ValueError("Learner unit has no running process")
    if not (Path("/proc") / str(pid) / "exe").samefile(binary):
        raise ValueError("running Learner executable differs from selected release")
    process_config(pid, "learner", config_path)
    return pid


def counter_delta(first, last):
    keys = first.keys() | last.keys()
    changes = {key: last.get(key, 0) - first.get(key, 0) for key in sorted(keys)}
    if any(change < 0 for change in changes.values()):
        raise ValueError("runtime counter went backwards during observation")
    return changes


def ratio(count, total):
    return count / total if total else None


def window_metrics(first, last, elapsed_ns, lags):
    runtime = counter_delta({key: first[key] for key in COUNTERS},
                            {key: last[key] for key in COUNTERS})
    seconds = elapsed_ns / 1_000_000_000
    lag_samples = [lag for lag in lags if lag is not None]
    midpoint = len(lag_samples) // 2
    lag_change = None
    if midpoint:
        early, late = lag_samples[:midpoint], lag_samples[-midpoint:]
        lag_change = round(sum(late) / midpoint - sum(early) / midpoint)
    decided = runtime["decisions"] + runtime["decision_refusals"]
    return {
        **runtime,
        "elapsed_seconds": seconds,
        "ingress_per_second": runtime["ingress_records"] / seconds,
        "decisions_per_second": runtime["decisions"] / seconds,
        "sampled_ingress_lag_ns": {
            "samples": len(lag_samples),
            "maximum": max(lag_samples, default=None),
            "late_minus_early_mean": lag_change,
        },
        # Denominators: decisions the kernel completed (chosen, baseline or
        # Unknown), and every decision attempt including refusals.
        "chosen_ratio": ratio(runtime["decisions_chosen"], runtime["decisions"]),
        "unknown_ratio": ratio(runtime["decisions_unknown"], runtime["decisions"]),
        "refusal_ratio": ratio(runtime["decision_refusals"], decided),
    }


def process_sample(pid, group):
    proc = Path("/proc") / str(pid)
    member = "0::" + group
    if member not in (proc / "cgroup").read_text().splitlines():
        raise ValueError("process left selected cgroup")
    # comm is parenthesized and may contain spaces or a closing parenthesis.
    stat = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    status = dict(line.split(":", 1) for line in (proc / "status").read_text().splitlines())
    result = {
        "pid": pid, "start_ticks": int(stat[19]), "name": status["Name"].strip(),
        "cpu_ticks": int(stat[11]) + int(stat[12]),
        "rss_kib": int(status["VmRSS"].split()[0]),
        "peak_rss_kib": int(status["VmHWM"].split()[0]),
        "threads": int(status["Threads"]),
        "main_thread_allowed_cpus": status["Cpus_allowed_list"].strip(),
    }
    if (proc / "stat").read_text().rsplit(")", 1)[1].split()[19] != stat[19]:
        raise ValueError("PID reused during resource observation")
    return result


def resource_sample(unit):
    """One observation of a systemd unit and its main process on cgroup v2."""
    try:
        properties = subprocess.check_output(
            ["systemctl", "show", unit, "-p", "MainPID", "-p", "ControlGroup"],
            text=True, timeout=5,
        )
        props = dict(line.split("=", 1) for line in properties.splitlines())
        pid = int(props["MainPID"])
        group = props["ControlGroup"]
        if pid <= 0 or not group.startswith("/") or group == "/":
            raise ValueError("unit has no live main process")
        cgroup = Path("/sys/fs/cgroup") / group.lstrip("/")
        members = [int(line) for line in (cgroup / "cgroup.procs").read_text().splitlines()]
        processes = []
        for member in sorted(set(members)):
            try:
                processes.append(process_sample(member, group))
            except (OSError, KeyError, IndexError, ValueError) as error:
                processes.append({"pid": member, "unavailable": str(error)})
        main = next((process for process in processes if process["pid"] == pid), None)
        if main is None or "start_ticks" not in main:
            raise ValueError("main process changed or could not be read")
        cpu = dict(line.split() for line in (cgroup / "cpu.stat").read_text().splitlines())
        sample = {
            "pid": pid, "start_ticks": main["start_ticks"], "cgroup": group,
            "processes": processes,
            "cgroup_memory_bytes": int((cgroup / "memory.current").read_text()),
            "cpu_max": ((cgroup / "cpu.max").read_text().strip()
                        if (cgroup / "cpu.max").exists() else None),
            "cpu_counters": {k: int(cpu[k]) for k in ("usage_usec", "nr_throttled", "throttled_usec") if k in cpu},
        }
        peak = cgroup / "memory.peak"
        if peak.exists():
            sample["cgroup_peak_memory_bytes"] = int(peak.read_text())
        return sample
    except (OSError, KeyError, ValueError, IndexError, subprocess.SubprocessError) as error:
        return {"unavailable": str(error)}


def resource_window(first, last, elapsed):
    result = {"first": first, "last": last}
    identity = ("pid", "start_ticks", "cgroup")
    if ("unavailable" in first or "unavailable" in last or elapsed <= 0
            or any(first[name] != last[name] for name in identity)):
        return result
    first_cpu, last_cpu = first["cpu_counters"], last["cpu_counters"]
    if first_cpu.keys() != last_cpu.keys():
        return result
    delta = {key: last_cpu[key] - value for key, value in first_cpu.items()}
    if all(value >= 0 for value in delta.values()):
        result["cgroup_cpu_delta"] = delta
        result["elapsed_seconds"] = elapsed
        if "usage_usec" in delta:
            result["mean_cpu_cores"] = delta["usage_usec"] / (elapsed * 1_000_000)
    return result


def compare_windows(previous, report):
    if previous["unit"] != report["unit"] or previous["window_seconds"] != report["window_seconds"]:
        raise ValueError("comparison requires the same unit and requested window length")
    if previous["measurement_schema"] != report["measurement_schema"]:
        raise ValueError("comparison requires the same measurement schema")
    old, new = previous.get("metrics", {}), report.get("metrics", {})
    keys = ("ingress_per_second", "decisions_per_second", "shed_records",
            "runlog_dropped_records") + RATIOS
    changes = {}
    for key in keys:
        before, after = old.get(key), new.get(key)
        changes[key] = None if before is None or after is None else after - before
    return {
        "previous_release": previous.get("release"),
        "current_release": report.get("release"),
        "previous_observation": {"result": previous["result"], "reason": previous.get("reason")},
        "current_observation": {"result": report["result"], "reason": report.get("reason")},
        "previous_control": previous.get("control"),
        "current_control": report.get("control"),
        "changes": changes,
    }


def control_evidence(status):
    """The installed model and control snapshot the last status carried."""
    return {
        "model_sha256": status.get("model_sha256"),
        "model_epoch": status.get("model_epoch"),
        "model_fault": status.get("model_fault"),
        "model_unavailable": status.get("model_unavailable"),
        "market_degraded": status.get("market_degraded"),
        "market_trades": status.get("market_trades"),
        "control_sha256": status.get("control_sha256"),
        "control_valid_until_ns": status.get("control_valid_until_ns"),
        "control_continuation_evidence_sha256": status.get("control_continuation_evidence_sha256"),
        "control_eligibility": status.get("control_eligibility"),
        "control_constraints": status.get("control_constraints"),
        "semantic": status.get("semantic"),
    }


def readiness(status, runtime, model_configured):
    pending = "official read not admitted: public request bootstrap or cooldown pending"
    if (runtime.get("public_requests_ready") is False
            or (runtime.get("public_requests_ready") is None
                and pending in (status.get("authority_faults") or {}).values()
                and not status["book_valid"])):
        return "WAITING_REQUEST_WINDOW"
    if not status["book_valid"] or status.get("missing_public_sources"):
        return "WAITING_MARKET"
    if not model_configured:
        return "MARKET_CONNECTED"
    if (status.get("model_fault") or status.get("model_unavailable")
            or status.get("market_degraded") or status.get("model_sha256") is None):
        return "MODEL_WARMING"
    eligibility = status.get("control_eligibility") or {}
    if (status.get("control_continuation_evidence_sha256")
            and (status.get("control_valid_until_ns") or 0) > status["snapshot_ns"]
            and all(eligibility.get(name) is True for name in (
                "statistical_scope_valid", "operating_budget_valid", "model_risk_valid"))
            and eligibility.get("constraint_infeasible") is False):
        return "CONTROL_READY"
    return "MODEL_READY"


def decision_evidence(status):
    """The last decision summary the status carried, with its age."""
    decision = status.get("last_decision")
    if decision is None:
        return None
    snapshot_ns = status["snapshot_ns"]
    return {
        **decision,
        "snapshot_ns": snapshot_ns,
        "age_at_snapshot_ns": snapshot_ns - decision["now_ns"],
        "review_due_at_snapshot": snapshot_ns >= decision["review_ns"],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("instance", nargs="?")
    parser.add_argument("--expected-release")
    parser.add_argument("--installed-release", help="observe an instance pinned to this installed release digest")
    parser.add_argument("--compare", type=Path, help="previous JSON report from the same unit")
    parser.add_argument(
        "--compare-reports", nargs=2, type=Path, metavar=("PREVIOUS", "CURRENT"),
        help="compare two saved reports without contacting the target",
    )
    parser.add_argument("--require-decision", action="store_true",
                        help="require at least one completed decision in the window")
    parser.add_argument("--require-control", action="store_true",
                        help="require an installed control publication with current local continuation evidence")
    parser.add_argument("--market-only", action="store_true",
                        help="require live public market progress, allowing the model to warm up")
    parser.add_argument("--startup", action="store_true",
                        help="verify the running release and status socket without requiring market or model readiness")
    parser.add_argument("--seconds", type=int, help="observation window in seconds (default: 20)")
    args = parser.parse_args()
    if args.compare_reports is not None:
        if (args.instance or args.expected_release or args.installed_release or args.compare
                or args.require_decision or args.require_control or args.startup
                or args.market_only or args.seconds is not None):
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
    if args.startup and (args.market_only or args.require_decision or args.require_control):
        parser.error("--startup cannot be combined with market, decision or control acceptance")
    if args.market_only and (args.require_decision or args.require_control):
        parser.error("--market-only cannot be combined with decision or control acceptance")
    release_path = Path("/opt/mm/current")
    if args.installed_release:
        if not re.fullmatch(r"[a-f0-9]{64}", args.installed_release):
            parser.error("--installed-release must be a SHA-256 digest")
        release_path = Path("/opt/mm/releases") / args.installed_release
    unit = "mm-shadow@" + args.instance + ".service"
    report = {
        "unit": unit,
        "utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "window_seconds": seconds,
        "measurement_schema": MEASUREMENT_SCHEMA,
    }
    try:
        release = release_path.resolve(strict=True)
        if args.installed_release and release != release_path:
            raise ValueError("installed release path is not immutable")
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
        config_path = path.with_name("config.json")
        config_bytes = config_path.read_bytes()
        config = json.loads(config_bytes)
        report["config_file_sha256"] = hashlib.sha256(config_bytes).hexdigest()
        model_configured = config.get("model_lifecycle") is not None
        report["model_lifecycle_configured"] = model_configured
        units = (unit, "mm-learner@" + args.instance + ".service")
        resource_start = {name: (resource_sample(name), time.monotonic()) for name in units}
        deadline = time.monotonic() + seconds
        first = None
        lags = []
        last_publication = None
        last_ingress_records = None
        model_hashes = set()
        control_hashes = set()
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
                if status.get("model_sha256") is not None:
                    model_hashes.add(status["model_sha256"])
                if status.get("control_sha256") is not None:
                    control_hashes.add(status["control_sha256"])
                if first is None:
                    process_config(pid, "shadow", config_path)
                    first = (pid, seq, published_ns, runtime)
                    report["first_sequence"] = seq
                    report["first_book"] = [status["book_epoch"], status["book_sequence"]]
                    report["first_retained_facts"] = status.get("retained_facts")
                if pid != first[0] or seq < report.get("last_sequence", first[1]):
                    raise RuntimeError("Shadow restarted or sequence went backwards during observation")
                report.update(pid=pid, last_sequence=seq, book_valid=status["book_valid"],
                              missing_public_sources=status.get("missing_public_sources"),
                              halt_reasons=status.get("halt_reasons"),
                              control=control_evidence(status))
                report["phase"] = readiness(status, runtime, model_configured)
                report["request_window"] = {
                    "ready": runtime.get("public_requests_ready"),
                    "not_before_ms": runtime.get("public_requests_not_before_ms"),
                }
                report["trading_sends"] = runtime.get("trading_sends")
                report["last_retained_facts"] = status.get("retained_facts")
                report["retained_wal_bytes"] = runtime.get("retained_wal_bytes")
                report["log_health"] = {name: runtime.get(name) for name in (
                    "runlog_dropped_records", "runlog_truncated_diagnostics",
                    "runlog_persistence_errors")}
                report["request_diagnostics"] = runtime.get("request_diagnostics")
                sends = report["trading_sends"]
                if (not isinstance(sends, dict)
                        or set(sends) != {"confirmed_responses", "transport_attempts", "transport_failures"}
                        or any(type(value) is not int or value != 0 for value in sends.values())):
                    raise RuntimeError("Shadow trading transport counters are missing or nonzero")
                report["last_book"] = [status["book_epoch"], status["book_sequence"]]
                report.pop("sample_error", None)
                last_status = status
                if args.startup:
                    if model_configured or config.get("public_learning") is not None:
                        report["learner_pid"] = learner_identity(units[1], binary, config_path)
                    break
            except (OSError, ValueError) as error:
                report.setdefault("first_sample_error", str(error))
                report["sample_error"] = str(error)
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            time.sleep(min(1, remaining))
        report["unit_resources"] = {}
        for name, (start_sample, started) in resource_start.items():
            end_sample = resource_sample(name)
            report["unit_resources"][name] = resource_window(start_sample, end_sample, time.monotonic() - started)
        if last_status is not None:
            report["last_decision"] = decision_evidence(last_status)
        if release_path.resolve(strict=True) != release:
            raise ValueError("selected release changed during observation")
        if "sample_error" in report:
            raise ValueError(report["sample_error"])
        if config_path.read_bytes() != config_bytes:
            raise ValueError("instance config changed during observation")
        if args.startup:
            report["result"] = "process_started"
            print(json.dumps(report, ensure_ascii=False))
            return 0
        report["sampled_model_hashes"] = sorted(model_hashes)
        report["sampled_control_hashes"] = sorted(control_hashes)
        if last_publication <= first[2]:
            raise ValueError("no observed status publication advancement")
        report["metrics"] = window_metrics(first[3], runtime, last_publication - first[2], lags)
        metrics = report["metrics"]
        if runtime.get("retained_wal_bytes") is not None and first[3].get("retained_wal_bytes") is not None:
            metrics["retained_wal_net_bytes"] = runtime["retained_wal_bytes"] - first[3]["retained_wal_bytes"]
        for name in ("request_diagnostics", "trading_sends"):
            if name in runtime and name in first[3]:
                metrics[name] = counter_delta(first[3][name], runtime[name])
        if "request_diagnostics" in metrics:
            metrics["diagnostic_requests_per_second"] = (
                metrics["request_diagnostics"]["encoded_requests"] / metrics["elapsed_seconds"])
        if "economic_candidates" in runtime and "economic_candidates" in first[3]:
            metrics["economic_candidates"] = counter_delta(
                {"count": first[3]["economic_candidates"]},
                {"count": runtime["economic_candidates"]},
            )["count"]
            metrics["economic_candidates_per_second"] = metrics["economic_candidates"] / metrics["elapsed_seconds"]
        if report["last_sequence"] <= report["first_sequence"]:
            raise ValueError("no observed fact sequence advancement")
        if report["first_book"] == report["last_book"]:
            raise ValueError("no observed public book update")
        if metrics["shed_records"]:
            raise ValueError("Shadow shed ingress records during observation")
        if not report["book_valid"] or report["missing_public_sources"]:
            raise ValueError("public book or source coverage incomplete")
        control = report["control"]
        if not args.market_only and (
                control["model_fault"] or control["model_unavailable"] or control["model_sha256"] is None):
            raise ValueError("model unavailable; inspect model fields and the Learner's control-learner.json")
        if args.require_control and not control["control_continuation_evidence_sha256"]:
            raise ValueError("no current local continuation installed; inspect control-learner.json and model_lifecycle.json")
        report["result"] = "observed_progress"
        if args.require_decision and not metrics["decisions"]:
            raise ValueError("no completed decision in the observation window")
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

#!/usr/bin/env python3
"""Summarize one shadow run directory; optionally pack the result bundle.

usage: mm-report.py RUN_DIR [--bin exchange-offline] [--full-replay] [--out DIR] [--pack]

Reads (never writes) RUN_DIR: config.json, runlog/, both alerts files, report.json,
the WAL files' sizes and archive/. Writes DIR/summary.md and DIR/summary.json
(DIR defaults to ./mm-report-<run>-<UTC time>). With --bin it also runs the
binary's offline, read-only `wal-verify` (core WAL) and `evidence-report`
(evidence WAL) and merges their JSON. With --pack it writes DIR.tar.gz holding
only the two summaries, the runlog files and the active and previous alerts: no WAL bytes.

Exit code: 0; 2 when a --bin tool reported failure (the summaries are still
written); 1 on usage or read errors. Standard library only.
"""
import argparse
import collections
import glob
import json
import os
import re
import statistics
import subprocess
import sys
import tarfile
import time

# Halts every public shadow latches: nothing has been reconciled (there is
# no account), and the stop itself.
EXPECTED_HALTS = {"reconciliation_required", "shutdown_requested"}
OVERLOADS = {"reconnect_ingress_overload", "private_ingress_overload", "halt_public_ingress_overload"}


def read_json(path, default=None):
    try:
        with open(path) as f:
            return json.load(f)
    except (OSError, ValueError):
        return default


def read_lines(path):
    """JSON lines; an incomplete or broken line is counted, not fatal."""
    good, bad = [], 0
    try:
        with open(path, errors="replace") as f:
            for raw in f:
                raw = raw.strip()
                if not raw:
                    continue
                try:
                    good.append(json.loads(raw))
                except ValueError:
                    bad += 1
    except OSError:
        pass
    return good, bad


def size(paths):
    total = 0
    for path in paths:
        try:
            if os.path.isfile(path):
                total += os.path.getsize(path)
        except FileNotFoundError:
            continue
    return total


def _millis(values, key):
    value = values.get(key)
    return round(value / 1e6, 3) if isinstance(value, (int, float)) else None


def latency_summary(events):
    """Summarize every latency histogram without presenting sparse data as a pass."""
    out = {}
    for event in events:
        reason = event.get("reason")
        values = event.get("values")
        if not isinstance(reason, str) or not reason.startswith("latency_") or not isinstance(values, dict):
            continue
        item = out.setdefault(reason, {"windows": 0, "records": 0})
        item["windows"] += 1
        item["records"] += int(values.get("count", 0) or 0)
        for source, target in (("p50_ns", "p50_ms"), ("p95_ns", "p95_ms"),
                               ("p99_ns", "p99_ms"), ("p999_ns", "p999_ms"),
                               ("max_ns", "max_ms")):
            converted = _millis(values, source)
            if converted is not None:
                item[target] = max(item.get(target, 0), converted)
        if values.get("quantiles_are_bucket_upper_bounds"):
            item["quantiles_are_bucket_upper_bounds"] = True
    return out


def operational_summary(events):
    """Aggregate the separated event, decision, proposal, send and fill counters."""
    fields = ("events", "decisions", "proposals", "compute_deadlines", "sends", "fills")
    totals = dict.fromkeys(fields, 0)
    windows = 0
    for event in events:
        if event.get("reason") != "operational_rates" or not isinstance(event.get("values"), dict):
            continue
        windows += 1
        for field in fields:
            totals[field] += int(event["values"].get(field, 0) or 0)
    totals["windows"] = windows
    return totals


def compute_deadline_reasons(events):
    """Keep only explicit runlog evidence for why a ComputeDeadline occurred."""
    reasons = collections.Counter()
    for event in events:
        text = " ".join(str(event.get(key, "")) for key in ("reason", "detail"))
        compact = re.sub(r"[^a-z]", "", text.lower())
        if "computedeadline" not in compact and "computeddeadline" not in compact:
            continue
        reasons[event.get("detail") or event.get("reason") or "unspecified"] += 1
    return dict(sorted(reasons.items()))


def ingress_batch_summary(events):
    batches = records = 0
    maximum = 0
    windows = 0
    for event in events:
        if event.get("reason") != "ingress_batch" or not isinstance(event.get("values"), dict):
            continue
        values = event["values"]
        windows += 1
        batches += int(values.get("batches", 0) or 0)
        records += int(values.get("records", 0) or 0)
        maximum = max(maximum, int(values.get("max", 0) or 0))
    return {
        "windows": windows,
        "batches": batches,
        "records": records,
        "max_batch_records_lower_bound": maximum,
    }


def joint_coverage(status):
    coverage = status.get("joint_frame_coverage") if isinstance(status, dict) else None
    if not isinstance(coverage, dict):
        return None
    routes = coverage.get("routes")
    routes = routes if isinstance(routes, dict) else {}
    route_total = sum(int(value or 0) for value in routes.values())
    other_fields = ("completed_without_route", "no_new_likelihood", "rejected",
                    "unavailable", "without_joint_input")
    total = route_total + sum(int(coverage.get(field, 0) or 0) for field in other_fields)
    route_share = {
        route: {
            "count": int(count or 0),
            "share_of_all_frames": round((int(count or 0) / total) if total else 0.0, 6),
            "share_of_routed_frames": round((int(count or 0) / route_total) if route_total else 0.0, 6),
        }
        for route, count in sorted(routes.items())
    }
    return {
        "artifact_sha256": coverage.get("artifact_sha256"),
        "kernel_version": coverage.get("kernel_version"),
        "routes": route_share,
        "route_total": route_total,
        "total_frames": total,
        "unrouted": {field: int(coverage.get(field, 0) or 0) for field in other_fields},
    }


def runtime_summary(run, status, last_report, events):
    rates = operational_summary(events)
    report = last_report if isinstance(last_report, dict) else {}
    unknown = status.get("unknown_model_errors") if isinstance(status, dict) else None
    unknown = unknown if isinstance(unknown, list) else []
    return {
        "joint_frame_coverage": joint_coverage(status),
        "unknown_model_errors": unknown,
        "model_fault": status.get("model_fault") if isinstance(status, dict) else None,
        "model_unavailable": status.get("model_unavailable") if isinstance(status, dict) else None,
        "operational_rates": rates,
        "compute_deadline_reasons": compute_deadline_reasons(events),
        "ingress_batch": ingress_batch_summary(events),
        "latency": latency_summary(events),
        "peak_rss_bytes": report.get("peak_rss_bytes"),
        "maximum_ingress_lag_ns": report.get("maximum_ingress_lag_ns"),
        "shed_records": report.get("shed_records"),
        "decision_shadow_no_send": report.get("decision_shadow_no_send"),
        "send_fill_zero": (
            rates["windows"] > 0
            and report.get("decision_shadow_no_send") is True
            and rates["sends"] == 0
            and rates["fills"] == 0
        ),
        "status_file": os.path.join(run, "status.json"),
        "status_available": bool(status),
    }


def load_runlog(directory):
    files = sorted(glob.glob(os.path.join(directory, "runlog-*.ndjson")))
    events, truncated = [], 0
    for f in files:
        ev, bad = read_lines(f)
        for e in ev:
            e["_file"] = f
        events += ev
        truncated += bad
    return files, events, truncated


def runlog_summary(directory, loaded=None):
    files, events, truncated = loaded or load_runlog(directory)
    reason = collections.Counter(e.get("reason") for e in events)
    by = collections.Counter("%s/%s" % (e.get("category"), e.get("reason")) for e in events)
    disconnects = collections.Counter(
        ("%s: %s" % (e.get("reason"), e.get("detail", "")))[:160]
        for e in events if e.get("category") == "connection"
        and e.get("reason") != "connection_ready" and e.get("reason") not in OVERLOADS)
    out = {
        "files": len(files),
        "events": len(events),
        "truncated_lines": truncated,
        "processes": reason["process_start"],
        "exits": {k: v for k, v in sorted(reason.items()) if k and k.startswith("process_exit")},
        "resumes": {k: reason[k] for k in ("resume_after_clean_stop", "resume_after_unclean_stop") if reason[k]},
        "connections": reason["connection_ready"],
        "disconnects": dict(disconnects),
        "overloads": sum(reason[k] for k in OVERLOADS),
        "clock_jumps": reason["clock_jump"],
        "trips": dict(collections.Counter(e["reason"] for e in events if e.get("category") == "trip")),
        "book": dict(collections.Counter("%s: %s" % (e.get("reason"), e.get("detail", ""))
                                         for e in events if e.get("category") == "book")),
        "checkpoints": {"written": reason["core_checkpoint"], "failed": reason["core_checkpoint_failed"]},
        "wal_events": {k.split("/", 1)[1]: v for k, v in sorted(by.items())
                       if k.startswith("wal/") and not k.endswith("/core_checkpoint")},
        "counts": dict(sorted(by.items())),
    }
    out["operational_rates"] = operational_summary(events)
    out["compute_deadline_reasons"] = compute_deadline_reasons(events)
    out["ingress_batch"] = ingress_batch_summary(events)
    out["latency"] = latency_summary(events)
    lag = [e for e in events if e.get("reason") == "latency_ingress_lag" and isinstance(e.get("values"), dict)]
    if lag:
        n = sum(e["values"].get("count", 0) for e in lag)
        p99 = [e["values"]["p99_ns"] / 1e6 for e in lag if e["values"].get("count")]
        # Windows are the time since the previous latency line of the same process.
        rates, last = [], {}
        for e in lag:
            key = e.get("_file")
            prev = last.get(key)
            window = (e["mono_ns"] - prev) / 1e9 if prev is not None and e["mono_ns"] > prev else 10.0
            last[key] = e["mono_ns"]
            rates.append(e["values"].get("count", 0) / window)
        out["ingress_lag"] = {
            "windows": len(lag),
            "records": n,
            "mean_ms": round(sum(e["values"].get("sum_ns", 0) for e in lag) / max(1, n) / 1e6, 3),
            "window_p99_ms_median": round(statistics.median(p99), 2) if p99 else None,
            "window_p99_ms_max": round(max(p99), 2) if p99 else None,
            "max_ms": round(max(e["values"].get("max_ns", 0) for e in lag) / 1e6, 2),
            "records_per_s_median": round(statistics.median(rates), 1),
            "records_per_s_max": round(max(rates), 1),
        }
    starts = [e for e in events if e.get("reason") == "process_start"]
    out["process_starts"] = [{"wall_ms": e.get("wall_ms"), "mono_ns": e.get("mono_ns"),
                              "resume": (e.get("values") or {}).get("resume")} for e in starts]
    return out


def allocated_bytes(directory):
    """Count allocated blocks, without following symlinks or double-counting hard links."""
    total = os.stat(directory).st_blocks * 512
    pending = [directory]
    hardlinks = set()
    while pending:
        directory = pending.pop()
        try:
            with os.scandir(directory) as entries:
                for entry in entries:
                    try:
                        metadata = entry.stat(follow_symlinks=False)
                    except FileNotFoundError:
                        continue
                    if entry.is_dir(follow_symlinks=False):
                        pending.append(entry.path)
                    elif metadata.st_nlink > 1:
                        identity = (metadata.st_dev, metadata.st_ino)
                        if identity in hardlinks:
                            continue
                        hardlinks.add(identity)
                    total += metadata.st_blocks * 512
        except FileNotFoundError:
            continue
    return total


def storage(run, config):
    core = config.get("core_wal") or os.path.join(run, "core.wal")
    evidence = config.get("evidence_wal") or os.path.join(run, "evidence.wal")

    def journal(path):
        return [path] + [p for p in glob.glob(path + ".seg*") if re.search(r"\.seg\d{6,}$", p)]

    def archived(path):
        pattern = re.compile(re.escape(os.path.basename(path)) + r"\.seg[0-9]{6,}(?:\..+)?$")
        directory = os.path.join(os.path.dirname(path), "archive")
        return [os.path.join(directory, name) for name in os.listdir(directory)
                if pattern.fullmatch(name) and not name.endswith(".tmp")]

    def existing_archive(path):
        try:
            return archived(path)
        except FileNotFoundError:
            return []

    core_archive = existing_archive(core)
    evidence_archive = existing_archive(evidence)
    archive = set(core_archive) | set(evidence_archive)
    alerts = ((config.get("alerts") or {}).get("file")) or os.path.join(run, "alerts.jsonl")
    runlog = ((config.get("runlog") or {}).get("directory")) or os.path.join(run, "runlog")
    out = {
        "core_wal_bytes": size(journal(core)),
        "evidence_wal_bytes": size(journal(evidence)),
        "checkpoint_bytes": size(glob.glob(core + ".ckpt*")),
        "core_archive_bytes": size(core_archive),
        "evidence_archive_bytes": size(evidence_archive),
        "archive_bytes": size(archive),
        "archive_files": len(archive),
        "archive_compressed_files": len([p for p in archive if re.search(r"\.seg[0-9]{6,}\.", p)]),
        "learning_bytes": size(glob.glob(os.path.join(os.path.dirname(core), "learning", "*"))),
        "alerts_bytes": size([alerts, alerts + ".previous"]),
        "incident_bytes": size(glob.glob(os.path.join(runlog, "incident-*.json"))
                               + glob.glob(os.path.join(runlog, "incident-*.json.after.ndjson"))),
        "quarantine_files": len(glob.glob(os.path.join(os.path.dirname(core), "quarantine", "*"))),
    }
    budget = config.get("storage_budget") or {}
    for field in ("maximum_instance_bytes", "minimum_free_bytes"):
        if field in budget:
            out[field] = budget[field]
    root = budget.get("directory", run)
    try:
        out["instance_allocated_bytes"] = allocated_bytes(root)
    except OSError:
        pass
    try:
        filesystem = os.statvfs(root)
        out["disk_free_bytes"] = filesystem.f_bavail * filesystem.f_frsize
    except OSError:
        pass
    return out


def run_tool(binary, ident, args):
    cmd = [binary, "--venue", ident["venue"], "--environment", ident["environment"],
           "--symbol", ident["symbol"]] + args
    try:
        p = subprocess.run(cmd, capture_output=True, text=True)
    except OSError as e:
        return {"command": cmd, "exit_code": None, "error": str(e), "report": None}
    first = p.stdout.strip().splitlines()[:1]
    report = None
    if first:
        try:
            report = json.loads(first[0])
        except ValueError:
            pass
    return {"command": cmd, "exit_code": p.returncode, "report": report, "stderr_tail": p.stderr[-2000:]}


def verdict(s):
    reasons = []
    r = s["runlog"]
    for k, v in r["exits"].items():
        if k != "process_exit_clean":
            reasons.append("%s x%d" % (k, v))
    if r["resumes"].get("resume_after_unclean_stop"):
        reasons.append("resume_after_unclean_stop x%d" % r["resumes"]["resume_after_unclean_stop"])
    if r["overloads"]:
        reasons.append("ingress overload x%d" % r["overloads"])
    if r["clock_jumps"]:
        reasons.append("clock jump x%d" % r["clock_jumps"])
    for k, v in r["trips"].items():
        if k.replace("halt_", "", 1) not in EXPECTED_HALTS:
            reasons.append("trip %s x%d" % (k, v))
    if r["checkpoints"]["failed"]:
        reasons.append("core_checkpoint_failed x%d" % r["checkpoints"]["failed"])
    for k, v in s["alerts"]["unexpected_by_kind"].items():
        reasons.append("alert %s x%d" % (k, v))
    last = s.get("last_report") or {}
    if last:
        model = last.get("model")
        if isinstance(model, str) and (model.startswith("ModelUnavailable") or model.startswith("ModelFault")):
            reasons.append(model)
        if last.get("clean_shutdown") is False:
            reasons.append("last run did not stop cleanly")
        if last.get("shed_records"):
            reasons.append("shed_records %d" % last["shed_records"])
        if last.get("failures"):
            reasons.append("failures %d" % last["failures"])
        if last.get("repaired_tails"):
            reasons.append("repaired WAL tails %d" % len(last["repaired_tails"]))
    for name in ("wal_verify", "evidence_report"):
        t = s.get(name)
        if t is not None and t.get("exit_code") != 0:
            reasons.append("%s failed (exit %s)" % (name, t.get("exit_code")))
    ev = (s.get("evidence_report") or {}).get("report") or {}
    gaps = (ev.get("book") or {}).get("gaps")
    if gaps:
        reasons.append("book sequence gaps %d" % gaps)
    runtime = s.get("runtime") or {}
    if not runtime.get("status_available"):
        reasons.append("status.json unavailable")
    if runtime.get("joint_frame_coverage") is None:
        reasons.append("JointFrameCoverage unavailable")
    if not runtime.get("send_fill_zero"):
        reasons.append("Send=0/Fill=0 Shadow evidence incomplete")
    return {"status": "attention" if reasons else "healthy", "reasons": reasons}


def markdown(s):
    run, v = s["run"], s["verdict"]
    lines = ["# mm-report: %s %s (%s)" % (run["venue"], run["symbol"], run["directory"]), ""]
    if v["status"] == "healthy":
        lines.append("**结论：正常**。没有异常退出、过载、时钟跳变或计划外的告警。")
    else:
        lines.append("**结论：需要关注**（%d 项）：" % len(v["reasons"]))
        lines += ["- %s" % x for x in v["reasons"]]
    r = s["runlog"]
    lines += ["", "生成时间 %s（UTC）。只读汇总；WAL 原文不在包里。" % s["generated_utc"], "",
              "## 进程与连接", "",
              "| 项 | 值 |", "|---|---|",
              "| 进程启动次数 | %d |" % r["processes"],
              "| 退出 | %s |" % (json.dumps(r["exits"], ensure_ascii=False) or "{}"),
              "| 重启方式 | %s |" % json.dumps(r["resumes"], ensure_ascii=False),
              "| 连接建立 | %d |" % r["connections"],
              "| 断连原因 | %s |" % (json.dumps(r["disconnects"], ensure_ascii=False)),
              "| 过载 | %d |" % r["overloads"],
              "| 时钟跳变 | %d |" % r["clock_jumps"],
              "| trip（halt） | %s |" % json.dumps(r["trips"], ensure_ascii=False),
              "| 检查点 | 写入 %d，失败 %d |" % (r["checkpoints"]["written"], r["checkpoints"]["failed"]),
              "| runlog 截断行 | %d |" % r["truncated_lines"]]
    lag = r.get("ingress_lag")
    if lag:
        lines += ["", "## 入口延迟", "",
                  "记录 %d 条；均值 %.2f ms；10 秒窗口 p99 的中位数 %s ms、最大 %s ms；单条最大 %s ms；"
                  "每秒记录数中位数 %s、最大 %s。" % (lag["records"], lag["mean_ms"], lag["window_p99_ms_median"],
                                           lag["window_p99_ms_max"], lag["max_ms"], lag["records_per_s_median"],
                                           lag["records_per_s_max"])]
    runtime = s.get("runtime") or {}
    rates = runtime.get("operational_rates") or {}
    lines += ["", "## Joint / QVI", "", "| 项 | 值 |", "|---|---|",
              "| JointFrameCoverage | %s |" % json.dumps(runtime.get("joint_frame_coverage"), ensure_ascii=False),
              "| decisions | %s |" % rates.get("decisions", 0),
              "| proposals | %s |" % rates.get("proposals", 0),
              "| ComputeDeadline | %s |" % rates.get("compute_deadlines", 0),
              "| ComputeDeadline 原因 | %s |" % json.dumps(runtime.get("compute_deadline_reasons", {}), ensure_ascii=False),
              "| Unknown 原因 | %s |" % json.dumps(runtime.get("unknown_model_errors", []), ensure_ascii=False),
              "| ingress batch | %s |" % json.dumps(runtime.get("ingress_batch", {}), ensure_ascii=False),
              "| Send | %s |" % rates.get("sends", 0),
              "| Fill | %s |" % rates.get("fills", 0),
              "| Send=0 且 Fill=0 | %s |" % runtime.get("send_fill_zero"),
              "| Shadow no-send 标记 | %s |" % runtime.get("decision_shadow_no_send"),
              "| Peak RSS bytes | %s |" % runtime.get("peak_rss_bytes"),
              "| maximum ingress lag ns | %s |" % runtime.get("maximum_ingress_lag_ns"),
              "| shed_records | %s |" % runtime.get("shed_records")]
    latency = runtime.get("latency") or {}
    if latency:
        lines += ["", "### 各阶段延迟", "", "| 阶段 | 样本 | P99.9 ms | 最大 ms |", "|---|---:|---:|---:|"]
        for stage, values in sorted(latency.items()):
            lines.append("| %s | %s | %s | %s |" % (
                stage, values.get("records", 0), values.get("p999_ms"), values.get("max_ms")))
        lines.append("分位数是 log2 直方图桶上界。样本不足时不据此宣称 P99.9 达标。")
    w = s["storage"]
    lines += ["", "## 存储", "", "| 项 | 字节 |", "|---|---|"]
    lines += ["| %s | %s |" % (k, "{:,}".format(v)) for k, v in w.items()]
    a = s["alerts"]
    lines += ["", "## 告警", "", "按类别：%s；计划外 %d 条。" % (json.dumps(a["by_kind"], ensure_ascii=False), a["unexpected"])]
    if s.get("last_report"):
        lines += ["", "## 最后一次运行报告（report.json）", "", "```", json.dumps(s["last_report"], ensure_ascii=False), "```"]
    for name, title in (("wal_verify", "wal-verify（core WAL）"), ("evidence_report", "evidence-report（evidence WAL）")):
        t = s.get(name)
        if t is None:
            continue
        lines += ["", "## " + title, "", "退出码 %s。" % t.get("exit_code")]
        rep = t.get("report") or {}
        if name == "evidence_report" and rep.get("summary"):
            lines += ["```"] + rep["summary"] + ["```"]
        elif rep:
            lines += ["```", json.dumps({k: rep[k] for k in list(rep)[:12]}, ensure_ascii=False)[:3000], "```"]
    return "\n".join(lines) + "\n"


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("run_dir")
    ap.add_argument("--bin", help="exchange-offline binary: also run wal-verify and evidence-report")
    ap.add_argument("--full-replay", action="store_true", help="pass --full-replay to wal-verify (slow)")
    ap.add_argument("--out")
    ap.add_argument("--pack", action="store_true", help="also write OUT.tar.gz (summaries, runlog, alerts)")
    a = ap.parse_args(argv)
    run = os.path.abspath(a.run_dir)
    if not os.path.isdir(run):
        print("mm-report: %s is not a directory" % run, file=sys.stderr)
        return 1
    config = read_json(os.path.join(run, "config.json"), {}) or {}
    status = read_json(os.path.join(run, "status.json"), {}) or {}
    contract = ((config.get("binding") or {}).get("contract") or {}).get("identity") or {}
    ident = {
        "venue": (config.get("binding") or {}).get("venue", "unknown"),
        "environment": (config.get("binding") or {}).get("environment", "live"),
        "symbol": contract.get("instrument", "unknown"),
    }
    runlog_dir = ((config.get("runlog") or {}).get("directory")) or os.path.join(run, "runlog")
    alerts_file = ((config.get("alerts") or {}).get("file")) or os.path.join(run, "alerts.jsonl")
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    out = os.path.abspath(a.out or "mm-report-%s-%s" % (os.path.basename(run), stamp))
    older_alerts, bad_older = read_lines(alerts_file + ".previous")
    active_alerts, bad_active = read_lines(alerts_file)
    alerts = older_alerts + active_alerts
    bad_alerts = bad_older + bad_active
    unexpected = [x for x in alerts if not (x.get("kind") == "halt" and x.get("reason") in EXPECTED_HALTS)]
    runlog_events = load_runlog(runlog_dir)
    s = {
        "generated_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "run": dict(ident, directory=run, private=config.get("private"),
                    execution=config.get("execution") is not None),
        "runlog": runlog_summary(runlog_dir, runlog_events),
        "storage": storage(run, config),
        "runtime": runtime_summary(run, status, read_json(os.path.join(run, "report.json")),
                                    runlog_events[1]),
        "alerts": {
            "count": len(alerts),
            "unreadable_lines": bad_alerts,
            "by_kind": dict(collections.Counter(x.get("kind") for x in alerts)),
            "by_kind_reason": dict(collections.Counter("%s:%s" % (x.get("kind"), x.get("reason")) for x in alerts)),
            "unexpected": len(unexpected),
            "unexpected_by_kind": dict(collections.Counter(
                x.get("kind") if x.get("kind") != "halt" else "halt %s" % x.get("reason") for x in unexpected)),
        },
        "last_report": read_json(os.path.join(run, "report.json")),
    }
    failed = False
    if a.bin:
        core = config.get("core_wal") or os.path.join(run, "core.wal")
        evidence = config.get("evidence_wal") or os.path.join(run, "evidence.wal")
        s["wal_verify"] = run_tool(a.bin, ident, ["wal-verify", "--wal", core] + (["--full-replay"] if a.full_replay else []))
        s["evidence_report"] = run_tool(a.bin, ident, ["evidence-report", "--wal", evidence])
        failed = any(s[k]["exit_code"] != 0 for k in ("wal_verify", "evidence_report"))
        # One process, one run of the receive clock: the start's wall time
        # turns exchange-minus-receive into an absolute delay estimate.
        ev = s["evidence_report"].get("report") or {}
        starts = s["runlog"]["process_starts"]
        offset = ((ev.get("exchange_time") or {}).get("offset_ms") or {}).get("p50")
        if len(starts) == 1 and offset is not None and (ev.get("exchange_time") or {}).get("runs") == 1:
            st = starts[0]
            s["evidence_report"]["latency_p50_ms_estimate"] = round(st["wall_ms"] - st["mono_ns"] / 1e6 - offset, 1)
    s["verdict"] = verdict(s)
    os.makedirs(out, exist_ok=True)
    with open(os.path.join(out, "summary.json"), "w") as f:
        json.dump(s, f, indent=1, ensure_ascii=False)
        f.write("\n")
    with open(os.path.join(out, "summary.md"), "w") as f:
        f.write(markdown(s))
    if a.pack:
        base = os.path.basename(out)
        with tarfile.open(out + ".tar.gz", "w:gz") as t:
            for name in ("summary.md", "summary.json"):
                t.add(os.path.join(out, name), arcname="%s/%s" % (base, name))
            for suffix in (".previous", ""):
                try:
                    t.add(alerts_file + suffix, arcname="%s/alerts.jsonl%s" % (base, suffix))
                except FileNotFoundError:
                    pass
            for f in sorted(glob.glob(os.path.join(runlog_dir, "*"))):
                if os.path.isfile(f) and (f.endswith(".ndjson") or f.endswith(".json")):
                    t.add(f, arcname="%s/runlog/%s" % (base, os.path.basename(f)))
        print(out + ".tar.gz")
    print(os.path.join(out, "summary.md"))
    print("verdict: %s %s" % (s["verdict"]["status"], "; ".join(s["verdict"]["reasons"])), file=sys.stderr)
    return 2 if failed else 0


if __name__ == "__main__":
    sys.exit(main())

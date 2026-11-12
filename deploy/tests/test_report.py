"""mm-report.py: summary of one run directory, and the result bundle.

The run directory here is built by hand (see fixtures/README.md); the field
shapes follow crates/exchange-connectors/src/runlog.rs and alerts.rs. The
`--bin` cases use a stand-in script that only echoes JSON, to test how the
report calls the binary and merges its output; it is not evidence about the
real tools (scripts/smoke.sh runs mm-report against the real binary).
Offline; no network.
"""
import json
import os
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
TOOL = os.path.join(ROOT, "deploy", "bin", "mm-report.py")


def line(seq, mono_s, category, reason, wall_ms=1_794_446_379_949, **kw):
    e = {"seq": seq, "mono_ns": int(mono_s * 1e9), "wall_ms": wall_ms + int(mono_s * 1000),
         "category": category, "reason": reason}
    e.update(kw)
    return json.dumps(e)


def lag(seq, mono_s, count, p99_ms, max_ms):
    return line(seq, mono_s, "latency", "latency_ingress_lag",
                values={"count": count, "sum_ns": count * 5_000_000, "p50_ns": 4_000_000,
                        "p99_ns": int(p99_ms * 1e6), "p999_ns": int(max_ms * 1e6), "max_ns": int(max_ms * 1e6)})


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


def make_run(d, troubled=True):
    with open(os.path.join(ROOT, "examples", "kraken-shadow.json")) as f:
        config = json.load(f)
    config["core_wal"] = os.path.join(d, "core.wal")
    config["evidence_wal"] = os.path.join(d, "evidence.wal")
    config["runlog"]["directory"] = os.path.join(d, "runlog")
    config["alerts"]["file"] = os.path.join(d, "alerts.jsonl")
    write(os.path.join(d, "config.json"), json.dumps(config))
    first = [
        line(0, 0.003, "process", "process_start", values={"resume": 0, "private": 0, "execution": 0, "pid": 1}, detail="0.1.0"),
        line(1, 0.4, "connection", "connection_ready", stream="public", epoch=0, detail="public_heartbeat"),
        lag(2, 10, 9000, 20.0, 60.0),
        lag(3, 20, 11000, 40.0, 97.8),
        line(4, 134, "wal", "core_checkpoint", wal_seq=379821,
             values={"archived": 0, "bytes": 41311, "elapsed_us": 25113, "record": 126552, "removed": 0}),
        line(5, 720, "process", "process_exit_clean", wal_seq=1929328, values={"dropped_total": 0}),
    ]
    second = [
        line(0, 720.1, "process", "process_start", values={"resume": 1, "private": 0, "execution": 0, "pid": 2}, detail="0.1.0"),
        line(1, 720.2, "process", "resume_after_clean_stop", values={"cleared": 1}),
        line(2, 720.5, "connection", "connection_ready", stream="public", epoch=0, detail="public_heartbeat"),
        lag(3, 730, 10000, 30.0, 50.0),
    ]
    if troubled:
        second += [
            line(4, 731, "connection", "ws_closed", stream="public", epoch=0, detail="websocket closed"),
            line(5, 732, "connection", "reconnect_ingress_overload", stream="public", epoch=1, detail="public backlog"),
            line(6, 733, "book", "book_invalid", wal_seq=5, detail="public_ingress_overload"),
            line(7, 734, "process", "clock_jump", values={"skew_ms": 5000, "gap_ms": 12000}),
            line(8, 735, "trip", "halt_wal_budget", wal_seq=9, detail="wal_budget"),
            line(9, 736, "wal", "core_checkpoint_failed", detail="too large"),
            line(10, 737, "process", "process_exit_error", detail="stream worker exhausted"),
        ]
    write(os.path.join(d, "runlog", "runlog-1794446379949-1-000000.ndjson"), "\n".join(first) + "\n")
    # The last line of a log cut by a kill is incomplete: skipped, counted.
    write(os.path.join(d, "runlog", "runlog-1794447100049-2-000000.ndjson"),
          "\n".join(second) + "\n" + '{"seq":99,"mono_ns":1,"cat')
    write(os.path.join(d, "runlog", "incident-1794447100049-2-0000.json"), json.dumps({"format": "runlog-incident-v1"}))
    alerts = [
        {"seq": 0, "wall_ms": 1, "kind": "halt", "reason": "reconciliation_required", "wal_seq": 1, "initial": True,
         "venue": "kraken", "symbol": "PF_XBTUSD"},
        {"seq": 1, "wall_ms": 2, "kind": "halt", "reason": "shutdown_requested", "wal_seq": 9, "venue": "kraken",
         "symbol": "PF_XBTUSD"},
    ]
    if troubled:
        alerts += [
            {"seq": 2, "wall_ms": 3, "kind": "clock_jump", "reason": "skew", "venue": "kraken", "symbol": "PF_XBTUSD"},
            {"seq": 3, "wall_ms": 4, "kind": "unclean_restart", "reason": "no stop record", "venue": "kraken",
             "symbol": "PF_XBTUSD"},
            {"seq": 4, "wall_ms": 5, "kind": "halt", "reason": "wal_budget", "venue": "kraken", "symbol": "PF_XBTUSD"},
        ]
    write(os.path.join(d, "alerts.jsonl"), "".join(json.dumps(a) + "\n" for a in alerts))
    write(os.path.join(d, "report.json"), json.dumps({
        "repaired_tails": [], "clean_shutdown": not troubled, "records": 642786, "failures": 0,
        "shed_records": 7 if troubled else 0, "clock_jumps": 1 if troubled else 0, "core_sequence": 1929328,
        "position": 0, "halted": ["reconciliation_required", "shutdown_requested"]}) + "\n")
    for name, size in [("core.wal", 1000), ("evidence.wal", 2000), ("core.wal.seg000002", 300),
                       ("core.wal.ckpt00000000000000000005", 40), ("archive/core.wal.seg000001", 5000),
                       ("archive/evidence.wal.seg000001.gz", 700)]:
        write(os.path.join(d, name), "x" * size)


def fake_bin(d, verify_ok=True):
    """Stand-in for exchange-connectors: echoes fixed JSON, records its argv."""
    path = os.path.join(d, "fake-bin")
    write(path, """#!/bin/sh
echo "$@" >> "%s/argv.txt"
case "$*" in
  *wal-verify*) echo '{"resumable":true,"consistent":%s,"head_sequence":9}'; exit %d ;;
  *evidence-report*) echo '{"chain":{"verified":true},"book":{"gaps":0},"records":{"total":12}}'; echo "summary line" >&2 ;;
esac
""" % (d, "true" if verify_ok else "false", 0 if verify_ok else 1))
    os.chmod(path, os.stat(path).st_mode | stat.S_IEXEC)
    return path


def run(*args):
    return subprocess.run([sys.executable, "-I", TOOL, *args], capture_output=True, text=True)


class ReportTest(unittest.TestCase):
    def setUp(self):
        t = tempfile.TemporaryDirectory()
        self.addCleanup(t.cleanup)
        self.tmp = t.name
        self.dir = os.path.join(self.tmp, "kraken-PF_XBTUSD")
        self.out = os.path.join(self.tmp, "out")

    def summary(self, *extra):
        p = run(self.dir, "--out", self.out, *extra)
        with open(os.path.join(self.out, "summary.json")) as f:
            s = json.load(f)
        with open(os.path.join(self.out, "summary.md")) as f:
            md = f.read()
        return p, s, md

    def test_a_troubled_run_is_counted_and_flagged(self):
        make_run(self.dir)
        p, s, md = self.summary()
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(s["run"]["venue"], "kraken")
        self.assertEqual(s["run"]["symbol"], "PF_XBTUSD")
        r = s["runlog"]
        self.assertEqual(r["processes"], 2)
        self.assertEqual(r["exits"], {"process_exit_clean": 1, "process_exit_error": 1})
        self.assertEqual(r["connections"], 2)
        self.assertEqual(r["disconnects"], {"ws_closed: websocket closed": 1})
        self.assertEqual(r["overloads"], 1)
        self.assertEqual(r["clock_jumps"], 1)
        self.assertEqual(r["trips"], {"halt_wal_budget": 1})
        self.assertEqual(r["checkpoints"], {"written": 1, "failed": 1})
        self.assertEqual(r["truncated_lines"], 1)
        lag = r["ingress_lag"]
        self.assertEqual(lag["records"], 30000)
        self.assertAlmostEqual(lag["mean_ms"], 5.0)
        self.assertEqual(lag["max_ms"], 97.8)
        self.assertEqual(lag["window_p99_ms_max"], 40.0)
        w = s["storage"]
        self.assertEqual(w["core_wal_bytes"], 1300)
        self.assertEqual(w["evidence_wal_bytes"], 2000)
        self.assertEqual(w["checkpoint_bytes"], 40)
        self.assertEqual(w["archive_bytes"], 5700)
        a = s["alerts"]
        self.assertEqual(a["by_kind"], {"halt": 3, "clock_jump": 1, "unclean_restart": 1})
        self.assertEqual(a["unexpected"], 3)
        self.assertEqual(s["last_report"]["shed_records"], 7)
        self.assertEqual(s["verdict"]["status"], "attention")
        reasons = " ".join(s["verdict"]["reasons"])
        for needle in ("clock", "process_exit_error", "overload", "unclean_restart", "shed", "wal_budget"):
            self.assertIn(needle, reasons)
        self.assertIn("需要关注", md.splitlines()[0] + md.splitlines()[2])

    def test_a_clean_run_is_healthy(self):
        make_run(self.dir, troubled=False)
        p, s, md = self.summary()
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(s["verdict"]["status"], "healthy", s["verdict"])
        self.assertEqual(s["alerts"]["unexpected"], 0)
        self.assertIn("正常", md)

    def test_the_binary_reports_are_merged_and_a_failure_shows(self):
        make_run(self.dir, troubled=False)
        p, s, _ = self.summary("--bin", fake_bin(self.tmp))
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(s["wal_verify"]["report"]["consistent"], True)
        self.assertEqual(s["evidence_report"]["report"]["records"]["total"], 12)
        with open(os.path.join(self.tmp, "argv.txt")) as f:
            argv = f.read().splitlines()
        self.assertIn("--venue kraken --environment live --symbol PF_XBTUSD wal-verify --wal %s/core.wal" % self.dir, argv)
        self.assertIn("--venue kraken --environment live --symbol PF_XBTUSD evidence-report --wal %s/evidence.wal"
                      % self.dir, argv)
        os.remove(os.path.join(self.tmp, "argv.txt"))
        p, s, _ = self.summary("--bin", fake_bin(self.tmp, verify_ok=False))
        self.assertEqual(p.returncode, 2)
        self.assertEqual(s["wal_verify"]["exit_code"], 1)
        self.assertEqual(s["verdict"]["status"], "attention")

    def test_the_pack_holds_summaries_runlog_and_alerts_but_no_wal(self):
        make_run(self.dir)
        p = run(self.dir, "--out", self.out, "--pack")
        self.assertEqual(p.returncode, 0, p.stderr)
        tar = self.out + ".tar.gz"
        with tarfile.open(tar) as t:
            names = sorted(m.name for m in t.getmembers() if m.isfile())
        base = os.path.basename(self.out)
        self.assertEqual(names, sorted([
            base + "/summary.md", base + "/summary.json", base + "/alerts.jsonl",
            base + "/runlog/runlog-1794446379949-1-000000.ndjson",
            base + "/runlog/runlog-1794447100049-2-000000.ndjson",
            base + "/runlog/incident-1794447100049-2-0000.json",
        ]))
        self.assertFalse(any(".wal" in n or "archive" in n for n in names))

    def test_a_missing_run_directory_is_an_error(self):
        p = run(os.path.join(self.tmp, "absent"), "--out", self.out)
        self.assertNotEqual(p.returncode, 0)
        self.assertFalse(os.path.exists(self.out))


if __name__ == "__main__":
    unittest.main()

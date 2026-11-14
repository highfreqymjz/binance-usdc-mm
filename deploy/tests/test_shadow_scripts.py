"""mm-shadow-run / mm-shadow-stop (the systemd ExecStart/ExecStop wrappers).

The service binary is replaced by a stand-in shell script that records its
argv and prints a report; this tests the wrappers' decisions (refusals,
fresh start vs --resume, stop file, exit codes), not the service.
Offline; needs bash and python3.
"""
import json
import os
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BIN = os.path.join(ROOT, "deploy", "bin")
BINANCE_DOC = os.path.join(ROOT, "crates", "exchange-connectors", "tests", "fixtures", "binance", "exchangeInfo.json")


class Wrapper(unittest.TestCase):
    def setUp(self):
        t = tempfile.TemporaryDirectory()
        self.addCleanup(t.cleanup)
        self.root = t.name
        self.run_dir = os.path.join(self.root, "binance-BTCUSDC")
        # Adapt the official example to a synthetic USDC contract for the wrapper.
        with open(BINANCE_DOC) as f:
            info = json.load(f)
        info["symbols"][0].update(symbol="BTCUSDC", pair="BTCUSDC", quoteAsset="USDC", marginAsset="USDC")
        instruments = os.path.join(self.root, "instruments.json")
        with open(instruments, "w") as f:
            json.dump(info, f)
        p = subprocess.run([sys.executable, "-I", os.path.join(BIN, "mm-mkconfig.py"), "--venue", "binance",
                            "--symbol", "BTCUSDC", "--instruments", instruments,
                            "--example", os.path.join(ROOT, "examples", "binance-shadow.json"),
                            "--out", self.run_dir], capture_output=True, text=True)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.fake = os.path.join(self.root, "fake-serve")
        with open(self.fake, "w") as f:
            f.write("""#!/usr/bin/env bash
echo "$@" >> "%s/argv.txt"
echo '{"clean_shutdown":true,"records":5}'
exit "${FAKE_RC:-0}"
""" % self.root)
        os.chmod(self.fake, os.stat(self.fake).st_mode | stat.S_IEXEC)

    def env(self, **kw):
        e = {"PATH": os.environ["PATH"], "VENUE": "binance", "SYMBOL": "BTCUSDC", "ENVIRONMENT": "live",
             "MM_BIN": self.fake, "MM_STATE_ROOT": self.root}
        e.update(kw)
        return e

    def start(self, **kw):
        return subprocess.run(["bash", os.path.join(BIN, "mm-shadow-run"), "binance-BTCUSDC"],
                              env=self.env(**kw), capture_output=True, text=True)

    def argv(self):
        with open(os.path.join(self.root, "argv.txt")) as f:
            return f.read().splitlines()

    def test_fresh_start_then_resume_and_reports_kept(self):
        p = self.start()
        self.assertEqual(p.returncode, 0, p.stderr)
        config = os.path.join(self.run_dir, "config.json")
        self.assertEqual(self.argv()[-1], "--venue binance --environment live --symbol BTCUSDC serve --config " + config)
        with open(os.path.join(self.run_dir, "report.json")) as f:
            self.assertEqual(json.load(f)["records"], 5)
        # A core WAL and a leftover stop file: resume, and the stop file goes.
        open(os.path.join(self.run_dir, "core.wal"), "w").close()
        open(os.path.join(self.run_dir, "stop"), "w").close()
        p = self.start(TAIL_POLICY="repair-torn")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertTrue(self.argv()[-1].endswith("--config %s --resume --tail-policy repair-torn" % config))
        self.assertFalse(os.path.exists(os.path.join(self.run_dir, "stop")))
        with open(os.path.join(self.run_dir, "reports.ndjson")) as f:
            self.assertEqual(len(f.read().splitlines()), 2)

    def test_the_service_exit_code_is_passed_on(self):
        p = self.start(FAKE_RC="1")
        self.assertEqual(p.returncode, 1)

    def test_a_throttle_stop_is_passed_on_and_never_restarted(self):
        # 75: the service stopped on a venue throttle it does not wait out
        # in-process (418, or Retry-After past its ceiling). A restart would
        # connect again before the limit lifts, so the unit must not restart.
        p = self.start(FAKE_RC="75")
        self.assertEqual(p.returncode, 75)
        with open(os.path.join(ROOT, "deploy", "systemd", "mm-shadow@.service")) as f:
            lines = [l.strip() for l in f if l.startswith("RestartPreventExitStatus=")]
        self.assertEqual(len(lines), 1)
        statuses = lines[0].split("=", 1)[1].split()
        for status in ("3", "75", "78"):
            self.assertIn(status, statuses)

    def rewrite(self, mutate):
        path = os.path.join(self.run_dir, "config.json")
        with open(path) as f:
            c = json.load(f)
        mutate(c)
        with open(path, "w") as f:
            json.dump(c, f)

    def test_anything_but_a_public_shadow_for_this_instance_is_refused(self):
        for mutate in (lambda c: c.update(private=True),
                       lambda c: c.update(execution={"x": 1}),
                       lambda c: c.update(control_socket="/tmp/s"),
                       lambda c: c["binding"]["contract"]["capabilities"].update(post_only=True),
                       lambda c: c.update(core_wal="/tmp/elsewhere/core.wal")):
            self.setUp()
            self.rewrite(mutate)
            p = self.start()
            self.assertEqual(p.returncode, 78, p.stderr)
            self.assertFalse(os.path.exists(os.path.join(self.root, "argv.txt")))
        self.setUp()
        p = self.start(SYMBOL="ETHUSDC")
        self.assertEqual(p.returncode, 78)
        self.assertIn("environment says", p.stderr)

    def test_a_compliance_halt_stops_before_start_and_exits_3(self):
        open(os.path.join(self.run_dir, "compliance_halt.json"), "w").close()
        p = self.start()
        self.assertEqual(p.returncode, 3)
        self.assertFalse(os.path.exists(os.path.join(self.root, "argv.txt")))

    def test_a_missing_config_exits_78(self):
        os.remove(os.path.join(self.run_dir, "config.json"))
        self.assertEqual(self.start().returncode, 78)

    def test_stop_writes_the_stop_file_and_waits_for_the_exit(self):
        stop = os.path.join(self.run_dir, "stop")
        # Stand-in service: exits once its stop file appears.
        svc = subprocess.Popen(["bash", "-c", 'while [ ! -e "$1" ]; do sleep 0.1; done; sleep 0.5', "svc", stop])
        # Reaped as soon as it exits, as systemd reaps a unit's main process.
        reaper = threading.Thread(target=svc.wait)
        reaper.start()
        t = time.time()
        p = subprocess.run(["bash", os.path.join(BIN, "mm-shadow-stop"), "binance-BTCUSDC"],
                           env=self.env(MAINPID=str(svc.pid), MM_STOP_WAIT_S="20"), capture_output=True, text=True)
        reaper.join()
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertTrue(os.path.exists(stop))
        self.assertGreater(time.time() - t, 0.4)
        # Nothing running: nothing to do.
        p = subprocess.run(["bash", os.path.join(BIN, "mm-shadow-stop"), "binance-BTCUSDC"],
                           env=self.env(), capture_output=True, text=True)
        self.assertEqual(p.returncode, 0)

    def test_stop_gives_up_after_the_wait(self):
        svc = subprocess.Popen(["sleep", "30"])
        self.addCleanup(svc.wait)
        self.addCleanup(svc.kill)
        p = subprocess.run(["bash", os.path.join(BIN, "mm-shadow-stop"), "binance-BTCUSDC"],
                           env=self.env(MAINPID=str(svc.pid), MM_STOP_WAIT_S="1"), capture_output=True, text=True)
        self.assertEqual(p.returncode, 1)
        self.assertIn("unclean", p.stderr)


if __name__ == "__main__":
    unittest.main()

"""mm-install.sh and mm-preflight.sh, run into temporary directories.

Install: --no-build with a stand-in binary file (the build itself is
`cargo build`, run by CI and scripts/smoke.sh elsewhere). Preflight: chronyc
and the binary are stand-in scripts on PATH that print fixed output, to test
the PASS/FAIL decisions. Offline; needs bash.
"""
import json
import os
import stat
import subprocess
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
INSTALL = os.path.join(ROOT, "deploy", "bin", "mm-install.sh")
PREFLIGHT = os.path.join(ROOT, "deploy", "bin", "mm-preflight.sh")


def script(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)
    os.chmod(path, os.stat(path).st_mode | stat.S_IEXEC)


def user():
    return subprocess.run(["id", "-un"], capture_output=True, text=True).stdout.strip()


class InstallTest(unittest.TestCase):
    def setUp(self):
        t = tempfile.TemporaryDirectory()
        self.addCleanup(t.cleanup)
        self.t = t.name
        self.target = os.path.join(self.t, "target")
        script(os.path.join(self.target, "release", "exchange-connectors"), "#!/bin/sh\necho stand-in\n")
        script(os.path.join(self.target, "release", "exchange-offline"), "#!/bin/sh\necho stand-in\n")
        script(os.path.join(self.target, "release", "account-economics"), "#!/bin/sh\necho stand-in\n")
        self.dirs = {k: os.path.join(self.t, k) for k in ("prefix", "units", "etc", "state")}

    def install(self, *extra):
        d = self.dirs
        return subprocess.run(["bash", INSTALL, "--no-build", "--target-dir", self.target, "--prefix", d["prefix"],
                               "--unit-dir", d["units"], "--config-dir", d["etc"], "--state-root", d["state"],
                               "--user", user(), *extra], capture_output=True, text=True)

    def test_dry_run_changes_nothing(self):
        p = self.install("--dry-run")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("+ install", p.stdout)
        self.assertIn("systemctl enable --now", p.stdout)
        for d in self.dirs.values():
            self.assertFalse(os.path.exists(d), d)

    def test_install_places_files_rewrites_units_and_keeps_existing_config(self):
        p = self.install()
        self.assertEqual(p.returncode, 0, p.stderr)
        d = self.dirs
        for f in ("bin/exchange-connectors", "bin/exchange-offline", "bin/mm-shadow-run", "bin/mm-decision-shadow-run", "bin/mm-shadow-stop", "bin/mm-mkconfig.py",
                  "bin/mm-report.py", "bin/mm-preflight.sh", "share/examples/binance-shadow.json", "share/deploy/README.md", "census/collect.py",
                  "census/venues/binance_usdm.py", "share/VERSION"):
            self.assertTrue(os.path.isfile(os.path.join(d["prefix"], f)), f)
        with open(os.path.join(d["units"], "mm-shadow@.service")) as f:
            unit = f.read()
        self.assertIn("ExecStart=%s/bin/mm-shadow-run %%i" % d["prefix"], unit)
        self.assertIn("ReadWritePaths=%s/%%i" % d["state"], unit)
        self.assertIn("EnvironmentFile=%s/%%i.env" % d["etc"], unit)
        self.assertIn("User=%s\n" % user(), unit)
        self.assertNotIn("/opt/mm", unit.replace("file:///opt/mm", ""))
        with open(os.path.join(d["units"], "mm-decision-shadow@.service")) as f:
            decision_unit = f.read()
        self.assertIn("ExecStart=%s/bin/mm-decision-shadow-run %%i" % d["prefix"], decision_unit)
        self.assertIn("ReadWritePaths=%s/%%i" % d["state"], decision_unit)
        with open(os.path.join(d["units"], "mm-census.service")) as f:
            census_unit = f.read()
        self.assertIn("collect.py --symbols ${CENSUS_SYMBOLS} --hours ${CENSUS_HOURS} --out %s/census" % d["state"], census_unit)
        self.assertNotIn("--venue", census_unit)
        self.assertNotIn("%i", census_unit)
        self.assertTrue(os.path.isdir(os.path.join(d["state"], "census")))
        # The operator's files and data are never touched by a second install.
        env = os.path.join(d["etc"], "shadow.env.example")
        with open(env, "w") as f:
            f.write("mine\n")
        data = os.path.join(d["state"], "binance-BTCUSDC")
        os.makedirs(data)
        with open(os.path.join(data, "core.wal"), "w") as f:
            f.write("wal")
        p = self.install()
        self.assertEqual(p.returncode, 0, p.stderr)
        with open(env) as f:
            self.assertEqual(f.read(), "mine\n")
        with open(os.path.join(data, "core.wal")) as f:
            self.assertEqual(f.read(), "wal")

    def test_a_missing_binary_or_user_is_refused(self):
        os.remove(os.path.join(self.target, "release", "exchange-connectors"))
        p = self.install()
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("missing", p.stderr)
        self.assertFalse(os.path.exists(self.dirs["prefix"]))


class PreflightTest(unittest.TestCase):
    def setUp(self):
        t = tempfile.TemporaryDirectory()
        self.addCleanup(t.cleanup)
        self.t = t.name
        self.state = os.path.join(self.t, "state")
        os.makedirs(self.state)
        self.path = os.path.join(self.t, "path")

    def stand_ins(self, offset="0.000021", leap="Normal", rate=9000.0, rc=0):
        script(os.path.join(self.path, "chronyc"), """#!/bin/sh
cat <<EOF
Reference ID    : 00000000 (time.example)
Leap status     : %s
System time     : %s seconds fast of NTP time
EOF
""" % (leap, offset))
        report = {"records_per_s": rate, "commit_latency_ms": {"p50": 1.0, "p99": 2.0, "max": 3.0},
                  "fsyncs": {"evidence": 10, "core": 10}}
        self.bin = os.path.join(self.t, "bin", "exchange-connectors")
        self.offline_bin = os.path.join(self.t, "bin", "exchange-offline")
        script(self.bin, "#!/bin/sh\necho live\n")
        script(self.offline_bin, "#!/bin/sh\necho '%s'\nexit %d\n" % (json.dumps(report), rc))

    def preflight(self, *extra):
        env = {"PATH": self.path + os.pathsep + os.environ["PATH"]}
        return subprocess.run(["bash", PREFLIGHT, "--bin", self.bin, "--offline-bin", self.offline_bin, "--state-root", self.state, "--skip-smoke",
                               "--gb-per-instance", "0", "--census-gb", "0", *extra],
                              env=env, capture_output=True, text=True)

    def test_all_checks_pass(self):
        self.stand_ins()
        p = self.preflight()
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        for name in ("time", "disk", "fds", "python3", "wal-bench"):
            self.assertRegex(p.stdout, r"PASS  %s" % name)
        self.assertIn("9000 records/s", p.stdout)

    def test_each_failure_fails_the_run(self):
        for kwargs, extra, name in [({"offset": "0.5"}, (), "time"),
                                    ({"leap": "Not synchronised"}, (), "time"),
                                    ({"rate": 10.0, "rc": 1}, (), "wal-bench"),
                                    ({}, ("--gb-per-instance", "100000000"), "disk")]:
            self.stand_ins(**kwargs)
            p = self.preflight(*extra)
            self.assertEqual(p.returncode, 1, (kwargs, p.stdout))
            self.assertRegex(p.stdout, r"FAIL  %s" % name)
            self.assertIn("preflight: FAILED", p.stdout)


if __name__ == "__main__":
    unittest.main()

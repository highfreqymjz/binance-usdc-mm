"""Run the actual remote preflight and cleanup in a temporary instance."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "deploy/bin/mm-deploy.sh"
SERVER = SCRIPT.read_text().split("<<'SERVER_SH' || true\n", 1)[1].split("\nSERVER_SH\n", 1)[0]
FUNCTIONS = SERVER[SERVER.index("check_versions()"):SERVER.index("stage_release()")]
CURRENT = "trader-learning-v26.json.gz"


def invoke(function, *args):
    command = 'set -eu\ndir=$1\nshift\n' + FUNCTIONS + function + ' "$@"'
    return subprocess.run(["bash", "-c", command, "_", *args], capture_output=True, text=True)


class Deploy(unittest.TestCase):
    def test_preflight(self):
        subprocess.run(["bash", "-n", SCRIPT], check=True)
        subprocess.run(["bash", "-n"], input=SERVER, text=True, check=True)
        switch = SERVER.split("\n  switch)\n")[1]
        self.assertLess(switch.index("stage_release"), switch.index("do_stop"))
        previous = dict(state=225, snapshot=133, online_stats=10, model=63)
        new = dict(previous, learning_checkpoint=CURRENT)

        def check(old=previous, **updates):
            return invoke("check_versions", ".", json.dumps(old), json.dumps(dict(new, **updates)),
                          "existing" if old else "fresh")

        self.assertEqual(check().stdout.strip(), CURRENT + " 0 0")
        self.assertEqual(check({}).stdout.strip(), CURRENT + " 1 0")
        self.assertEqual(check(model=65, snapshot=134).stdout.strip(), CURRENT + " 1 1")
        self.assertNotEqual(check(model=66, snapshot=135).returncode, 0)
        self.assertNotEqual(check(state=226).returncode, 0)
        self.assertNotEqual(check(learning_checkpoint="../core.wal").returncode, 0)

        self.assertNotEqual(check(model=62).returncode, 0)

    def test_retirement_requires_the_outgoing_reader_and_closed_instance(self):
        switch = SERVER.split("\n  switch)\n")[1]
        self.assertLess(switch.index("handback\n"), switch.index("retire_ledger check"))
        self.assertLess(switch.index("retire_ledger check"), switch.index("--switch"))
        self.assertLess(switch.index("--switch"), switch.index("cleanup_learning"))
        self.assertLess(switch.index("cleanup_learning"), switch.index("retire_ledger delete"))
        reader = SERVER[SERVER.index("handback_exposure()"):SERVER.index("handback_fail()")]
        with tempfile.TemporaryDirectory() as tmp:
            wal = Path(tmp) / "core.wal"
            wal.write_text("fixture")
            root = Path(tmp)
            config = dict(core_wal=str(wal), binding=dict(deployment="test"))
            (root / "config.json").write_text(json.dumps(config))
            report = dict(clean_shutdown=True, position=0, halted=["shutdown_requested"], deployment="test")
            (root / "report.json").write_text(json.dumps(report))
            segments = [root / ("core.wal" + suffix) for suffix in [".seg000001", ".ckpt" + "0"*19+"1"]]
            for path in segments:
                path.write_text("old")
            command = """set -euo pipefail
dir=$1
staged=/candidate
bin=/current/bin
retire=$3
closed=$4
handback_verify() { echo "300 digest"; }
reply=$2
as_mm() { echo dummy; }
sudo() {
  [[ $1 == -n && $2 == -u && $3 == mm ]] || exit 1
  shift 3
  [[ $1 == /current/bin/exchange-connectors && $8 == wal-exposure && $9 == --wal ]] || exit 1
  printf '%s' "$reply"
}
""" + reader + FUNCTIONS + 'retire_ledger check; if [[ $5 == delete ]]; then retire_ledger delete; fi'
            def run(reply, retire="1", closed="1", mode="delete"):
                return subprocess.run(["bash", "-c", command, "_", tmp, reply, retire, closed, mode],
                                      capture_output=True)
            flat = dict(position_confirmed=True, position=0, pending_commands=0, live_orders=0)
            for update in (dict(), dict(position_confirmed=False), dict(position=1), dict(position=False),
                           dict(live_orders=1), dict(pending_commands=1), None):
                reply = json.dumps(dict(flat, **update)) if update is not None else "invalid"
                result = run(reply, mode="check")
                self.assertEqual(result.returncode == 0, update == {}, result.stderr)
                if update != {}:
                    self.assertNotEqual(run(reply).returncode, 0)
            ok = json.dumps(flat)
            self.assertEqual(run(ok, retire="0").returncode, 0)
            self.assertNotEqual(run(ok, closed="0").returncode, 0)
            for name in ["handback.json", "handback.pending", "compliance_halt.json", "core.wal.extra"]:
                (root / name).touch()
                self.assertNotEqual(run(ok).returncode, 0)
                (root / name).unlink()
            link = root / "core.wal.seg000002"
            link.symlink_to(wal)
            self.assertNotEqual(run(ok).returncode, 0)
            link.unlink()
            (root / "report.json").write_text(json.dumps(dict(report, halted=["margin_call"])))
            self.assertNotEqual(run(ok).returncode, 0)
            (root / "report.json").write_text(json.dumps(report))
            self.assertEqual(wal.read_text(), "fixture")
            self.assertTrue(all(p.read_text() == "old" for p in segments))
            done = run(ok)
            self.assertEqual(done.returncode, 0, done.stderr)
            saved, = root.glob("closed-*.json")
            self.assertEqual(json.loads(saved.read_text()), dict(head="300 digest", report=report))
            self.assertEqual({p.name for p in root.iterdir()}, {"config.json", "report.json", saved.name})

    def test_selective_cleanup(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            keep = {".env", "mm.env", "core.wal", "handback.json", "trader-learning-vx.json.gz"}
            old = "trader-learning-v23.json.gz"
            for name in keep | {CURRENT, CURRENT + ".partial", old, "model_lifecycle.json"}:
                (directory / name).write_text(name)
            link = directory / (old + ".partial")
            link.symlink_to(directory / "core.wal")
            self.assertNotEqual(invoke("cleanup_learning", tmp, CURRENT, "0").returncode, 0)
            self.assertTrue((directory / old).is_file())
            link.unlink()
            for reset in ("0", "0", "1"):
                self.assertEqual(invoke("cleanup_learning", tmp, CURRENT, reset).returncode, 0)
                expected = keep | ({CURRENT} if reset == "0" else set())
                self.assertEqual({p.name for p in directory.iterdir()}, expected)
                for name in expected:
                    self.assertEqual((directory / name).read_text(), name)


if __name__ == "__main__":
    unittest.main()

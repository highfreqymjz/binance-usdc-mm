"""Run the actual remote preflight and cleanup in a temporary instance."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "deploy/bin/mm-deploy.sh"
SERVER = SCRIPT.read_text().split("<<'SERVER_SH' || true\n", 1)[1].split("\nSERVER_SH\n", 1)[0]
FUNCTIONS = SERVER[SERVER.index("check_versions()"):SERVER.index("stage_release()")]
CURRENT = "trader-learning-v23.json.gz"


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

        self.assertEqual(check().stdout.strip(), CURRENT + " 0")
        self.assertEqual(check({}).stdout.strip(), CURRENT + " 1")
        self.assertEqual(check(model=64).stdout.strip(), CURRENT + " 1")
        self.assertNotEqual(check(snapshot=134).returncode, 0)
        self.assertNotEqual(check(state=226).returncode, 0)
        self.assertNotEqual(check(learning_checkpoint="../core.wal").returncode, 0)

    def test_selective_cleanup(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            keep = {".env", "mm.env", "core.wal", "handback.json", "trader-learning-vx.json.gz"}
            old = "trader-learning-v22.json.gz"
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

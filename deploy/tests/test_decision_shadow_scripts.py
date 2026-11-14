"""Decision Shadow wrapper boundary checks. No connector or network is used."""
import hashlib
import json
import os
import stat
import subprocess
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BIN = os.path.join(ROOT, "deploy", "bin")
EXAMPLE = os.path.join(ROOT, "examples", "binance-shadow.json")


class DecisionShadowWrapper(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = tmp.name
        self.instance = os.path.join(self.root, "decision")
        os.makedirs(self.instance)
        with open(EXAMPLE) as source:
            config = json.load(source)
        config["core_wal"] = os.path.join(self.instance, "core.wal")
        config["evidence_wal"] = os.path.join(self.instance, "evidence.wal")
        config["stop_file"] = os.path.join(self.instance, "stop")
        config["model_release_file"] = {
            "path": os.path.join(self.instance, "release.json"),
            "sha256": "",
            "maximum_bytes": 1024,
        }
        self.release = config["model_release_file"]["path"]
        with open(self.release, "wb") as output:
            output.write(b"test fixture; wrapper-only")
        with open(self.release, "rb") as source:
            config["model_release_file"]["sha256"] = hashlib.sha256(source.read()).hexdigest()
        self.config = os.path.join(self.instance, "config.json")
        with open(self.config, "w") as output:
            json.dump(config, output)
        self.fake = os.path.join(self.root, "fake-bin")
        with open(self.fake, "w") as output:
            output.write(
                "#!/usr/bin/env bash\n"
                f'echo "$@" >> "{self.root}/argv.txt"\n'
                "echo '{\"clean_shutdown\":true}'\n"
            )
        os.chmod(self.fake, os.stat(self.fake).st_mode | stat.S_IEXEC)

    def env(self, **extra):
        env = {
            "PATH": os.environ["PATH"],
            "VENUE": "binance",
            "SYMBOL": "BTCUSDC",
            "ENVIRONMENT": "live",
            "MM_BIN": self.fake,
            "MM_STATE_ROOT": self.root,
        }
        env.update(extra)
        return env

    def start(self, **extra):
        return subprocess.run(
            ["bash", os.path.join(BIN, "mm-decision-shadow-run"), "decision"],
            env=self.env(**extra),
            capture_output=True,
            text=True,
        )

    def load_config(self):
        with open(self.config) as source:
            return json.load(source)

    def save_config(self, config):
        with open(self.config, "w") as output:
            json.dump(config, output)

    def test_hash_bound_release_runs_only_shadow_command(self):
        result = self.start()
        self.assertEqual(result.returncode, 0, result.stderr)
        with open(os.path.join(self.root, "argv.txt")) as source:
            argv = source.read().strip()
        self.assertIn(" shadow --config ", f" {argv} ")
        self.assertNotIn(" serve ", f" {argv} ")
        self.assertNotIn(" execution ", f" {argv} ")

    def test_release_hash_mismatch_is_refused_before_start(self):
        with open(self.release, "ab") as output:
            output.write(b"changed")
        result = self.start()
        self.assertEqual(result.returncode, 78)
        self.assertIn("SHA-256 does not match", result.stderr)
        self.assertFalse(os.path.exists(os.path.join(self.root, "argv.txt")))

    def test_release_outside_instance_and_order_capability_are_refused(self):
        config = self.load_config()
        config["model_release_file"]["path"] = os.path.join(self.root, "outside.json")
        self.save_config(config)
        result = self.start()
        self.assertEqual(result.returncode, 78)
        self.assertIn("inside the instance directory", result.stderr)

        config = self.load_config()
        config["binding"]["contract"]["capabilities"]["post_only"] = True
        self.save_config(config)
        result = self.start()
        self.assertEqual(result.returncode, 78)
        self.assertIn("capabilities are not all false", result.stderr)


if __name__ == "__main__":
    unittest.main()

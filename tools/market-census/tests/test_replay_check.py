"""Offline tests of replay_check.py on the real DOGEUSDC excerpt (no network)."""
import contextlib
import io
import json
import os
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

import replay_check as rc  # noqa: E402

EXCERPT = os.path.join(HERE, "fixtures", "l2", "bn-20261113-03-r1794538881-DOGEUSDC-excerpt.ndjson.gz")
# Line 12 is the REST snapshot marker; after it the 7 earlier diffs are dropped (u < L).
# Its top levels, copied from the snapshot body in the excerpt:
TOP_AFTER_SNAPSHOT = {"bids": [["0.065150", "64258"]], "asks": [["0.065160", "38362"]]}


def run(argv):
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        code = rc.main(argv)
    return code, json.loads(out.getvalue())


class Books(unittest.TestCase):
    def samples(self, rows):
        f = tempfile.NamedTemporaryFile("w", suffix=".ndjson", delete=False)
        for r in rows:
            f.write(json.dumps(r) + "\n")
        f.close()
        self.addCleanup(os.unlink, f.name)
        return f.name

    def test_equal_top_of_book_passes(self):
        path = self.samples([dict(TOP_AFTER_SNAPSHOT, i=12)])
        code, out = run(["books", "--src", "bn", "--symbol", "DOGEUSDC", "--levels", "1", "--samples", path, EXCERPT])
        self.assertEqual(code, 0)
        self.assertEqual(out["result"], {"samples": 1, "levels_compared": 2, "equal": 1})

    def test_one_atom_difference_fails(self):
        wrong = {"i": 12, "bids": [["0.065150", "64259"]], "asks": TOP_AFTER_SNAPSHOT["asks"]}
        code, out = run(["books", "--src", "bn", "--symbol", "DOGEUSDC", "--levels", "1", "--samples", self.samples([wrong]), EXCERPT])
        self.assertEqual(code, 1)
        self.assertEqual(out["result"]["unequal"], 1)

    def test_sample_before_snapshot_is_reported_invalid(self):
        code, out = run(["books", "--src", "bn", "--symbol", "DOGEUSDC", "--levels", "1",
                         "--samples", self.samples([dict(TOP_AFTER_SNAPSHOT, i=6)]), EXCERPT])
        self.assertEqual(code, 1)
        self.assertEqual(out["result"]["independent_invalid"], 1)


if __name__ == "__main__":
    unittest.main()

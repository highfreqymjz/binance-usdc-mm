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

    def test_one_atom_difference_on_the_ask_side_fails(self):
        # Reviewer addition: a check that compared only the bid ladder passed every test above.
        wrong = {"i": 12, "bids": TOP_AFTER_SNAPSHOT["bids"], "asks": [["0.065160", "38363"]]}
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


class Distinguish(unittest.TestCase):
    """Synthetic replay records in the market_replay output format (labelled as such)."""

    def events(self, rows):
        f = tempfile.NamedTemporaryFile("w", suffix=".ndjson", delete=False)
        for r in rows:
            f.write(json.dumps(r) + "\n")
        f.close()
        self.addCleanup(os.unlink, f.name)
        return f.name

    @staticmethod
    def obs(t, bids_hash="h", best="100"):
        return {"time": t, "reference": 1.0, "inventory": 0, "cash": 1.0, "market_source_time": 1.0,
                "bid_levels": 1, "ask_levels": 1, "bids_hash": bids_hash, "asks_hash": "a",
                "bids_top": [[best, 1]], "asks_top": [["101", 1]], "remaining": {}, "acknowledged": [],
                "cumulative_fills": {}, "order_generations": {}, "terminal_orders": 0}

    def test_trades_of_different_size_and_side_that_leave_the_observation_unchanged(self):
        def trade(i, qty, side):
            return {"i": i, "label": "trade", "obs": self.obs(i),
                    "facts": [{"trade": {"id": i, "side": side, "price": "100", "qty": qty}}]}
        rows = [{"i": 0, "label": "book_snapshot", "obs": self.obs(0), "facts": []},
                trade(1, "0.1", 1), trade(2, "5.0", 1), trade(3, "5.0", -1),
                {"i": 4, "label": "book_delta", "obs": self.obs(4, bids_hash="g"),
                 "facts": [{"delta": {"b": [["99", "1"]], "a": [], "seq": 2, "parent": 1}}]}]
        code, out = run(["distinguish", "--events", self.events(rows)])
        self.assertEqual(code, 0)
        self.assertEqual(out["observation_effect_by_label"]["trade"], {"batches": 3, "observation_unchanged": 3})
        self.assertEqual(out["consecutive_same_label_pairs"]["trade_qty"],
                         {"pairs": 1, "same_label_and_same_observation_change": 1})
        self.assertEqual(out["consecutive_same_label_pairs"]["trade_side"],
                         {"pairs": 1, "same_label_and_same_observation_change": 1})
        self.assertEqual(out["observation_effect_by_label"]["book_delta"],
                         {"batches": 1, "ladder_changed": 1, "best_level_changed": 0})


class Inputs(unittest.TestCase):
    def test_missing_recording_is_an_error_not_an_empty_pass(self):
        with self.assertRaises(OSError):
            list(rc.raw_lines(["/nonexistent/recording.ndjson.gz"]))

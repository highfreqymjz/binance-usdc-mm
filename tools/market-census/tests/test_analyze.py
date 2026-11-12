"""analyze.py on a hand-built dataset whose numbers can be checked with a pencil.

Book (symbol X): a snapshot every 5 s from t=1000 to t=2400.
  t < 1600 : bid 99.99 / ask 100.01  (mid 100.00)
  t >= 1600: bid 100.09 / ask 100.11 (mid 100.10)
Trades (taker side, price, size):
  e1 t=1100   buy  100.01 x1                -> maker sold 100.01; mid(1160)=100.00
  e2 t=1540   sell  99.98 x2 and 99.99 x1   -> one taker order; touch price 99.99; mid(1600)=100.10
  e3 t=1700   buy  100.11 x1                -> mid(1760)=100.10
  e4 t=2000   sell 100.09 x1                -> mid(2060)=100.10
Gross 60 s edge, bp = maker_dir * (mid - px) / px * 1e4:
  e1 = 0.01/100.01e-4 = 0.99990001, e2 = 0.11/99.99e-4 = 11.00110011,
  e3 = 0.01/100.11e-4 = 0.99890121, e4 = 0.01/100.09e-4 = 0.99910081
300 s blocks: 1100//300=3, 1540//300=5, 1700//300=5, 2000//300=6 -- e2 and e3 share block 5,
so the cluster SE differs from the naive SE; both are checked by hand below.
Split: t0=1100, t1=2000 -> cut = 1100 + 0.6*900 = 1640 -> train {e1,e2}, test {e3,e4}.
Trade-through model: only e2 prints THROUGH a resting quote (99.98 < bid 99.99 of the snapshot
at 1535, live 1535.3..1540.3) -> one fill at 99.99 with gross 11.00110011 bp.
"""
import gzip
import json
import math
import os
import shutil
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

import analyze as an  # noqa: E402
import dataset as dsm  # noqa: E402

G1 = 0.01 / 100.01 * 1e4
G2 = 0.11 / 99.99 * 1e4
G3 = 0.01 / 100.11 * 1e4
G4 = 0.01 / 100.09 * 1e4


def write_gz(path, rows):
    with gzip.open(path, "at") as f:
        for r in rows:
            f.write(json.dumps(r) + "\n")


class HandData(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.mkdtemp(prefix="census-an-")
        d = os.path.join(cls.tmp, "toy")
        os.makedirs(d)
        book = []
        for t in range(1000, 2401, 5):
            b, a = (99.99, 100.01) if t < 1600 else (100.09, 100.11)
            book.append({"s": "X", "t": float(t), "lt": float(t), "b": b, "a": a, "bq": 1, "aq": 1,
                         "m": (a + b) / 2, "i": (a + b) / 2, "f": 0.0})
        write_gz(os.path.join(d, "book-19700101-00.ndjson.gz"), book)
        tr = [(1100.0, 100.01, 1, "buy", 1), (1540.0, 99.98, 2, "sell", 2), (1540.0, 99.99, 1, "sell", 3),
              (1700.0, 100.11, 1, "buy", 5), (2000.0, 100.09, 1, "sell", 6)]
        rows = [{"s": "X", "t": t, "lt": t, "p": p, "q": q, "side": s, "id": i} for t, p, q, s, i in tr]
        rows.append(dict(rows[-1]))  # an exact duplicate (re-written after a resume)
        rows.append({"s": "X", "t": 1800.0, "lt": 1800.0, "p": 100.0, "q": 1, "side": "buy", "id": 9,
                     "k": "liquidation"})  # non-fill kinds are excluded from fills; their id still counts
        write_gz(os.path.join(d, "trades-19700101-00.ndjson.gz"), rows)
        cls.ds = dsm.load_unified(cls.tmp)
        cls.R, cls.ev, cls.fl = an.analyze(cls.ds, fee=2.0, fees=(2.0, 0.0, -1.0), rules=False)

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.tmp, ignore_errors=True)

    def test_events_merged_per_taker_order(self):
        self.assertEqual(len(self.ev), 4)
        self.assertEqual([e["nfill"] for e in self.ev], [1, 2, 1, 1])
        self.assertEqual([e["px"] for e in self.ev], [100.01, 99.99, 100.11, 100.09])
        self.assertEqual([e["mdir"] for e in self.ev], [-1, 1, -1, 1])
        for e, g in zip(self.ev, (G1, G2, G3, G4)):
            self.assertAlmostEqual(e["g60"], g, places=9)
            self.assertAlmostEqual(e["g300"], g, places=9)  # mid constant after the step

    def test_interpolated_mid(self):
        bk = self.ds.books["X"]
        self.assertAlmostEqual(an.mid_at(bk.T, bk.M, 1597.0), 100.04)   # 2/5 of the way to 100.10
        self.assertIsNone(an.mid_at(bk.T, bk.M, 2500.0))

    def test_split_and_means(self):
        R = self.R
        self.assertAlmostEqual(R["cut"], 1640.0)
        self.assertEqual((R["n_train"], R["n_test"]), (2, 2))
        n, m, se, t = R["touch"]["train"]["g60"]["net"]
        self.assertEqual(n, 2)
        self.assertAlmostEqual(m, (G1 + G2) / 2 - 2.0, places=9)
        n, m, se, t = R["touch"]["test"]["g60"]["gross"]
        self.assertAlmostEqual(m, (G3 + G4) / 2, places=9)
        # break-even fee = gross mean over all events
        self.assertAlmostEqual(R["touch"]["all"]["g60"]["gross"][1], (G1 + G2 + G3 + G4) / 4, places=9)

    def test_cluster_se_by_hand(self):
        v = [G1, G2, G3, G4]
        m = sum(v) / 4
        # blocks: 1100->3, 1540->5, 1700->5, 2000->6 ; G = 3
        sums = [v[0] - m, (v[1] - m) + (v[2] - m), v[3] - m]
        want = math.sqrt(sum(x * x for x in sums) * 3 / 2) / 4
        self.assertAlmostEqual(self.R["cluster_se"], want, places=9)
        naive = math.sqrt(sum((x - m) ** 2 for x in v) / 3 / 4)
        self.assertAlmostEqual(self.R["naive_se"], naive, places=9)

    def test_cluster_se_small(self):
        self.assertAlmostEqual(an.cluster_se([1, 2, 3, 6], ["a", "a", "b", "b"]), 1.5)
        # singleton clusters reduce to the naive SE
        v = [1.0, 4.0, 2.0, 7.0]
        self.assertAlmostEqual(an.cluster_se(v, [1, 2, 3, 4]), an.naive_se(v))

    def test_trade_through(self):
        th = self.fl["through"]
        self.assertEqual(len(th), 1)
        self.assertEqual(th[0]["q"], 99.99)
        self.assertAlmostEqual(th[0]["g60"], G2, places=9)
        self.assertEqual(len(self.fl["touch"]), 4)  # every print touches a resting quote
        n, m, se, t = self.R["quote"]["through"]["all"]["g60"]["net"]
        self.assertEqual(n, 1)
        self.assertTrue(math.isnan(m))  # a single fill: no mean/SE reported (n < 2)

    def test_fee_sensitivity_with_rebate(self):
        rows = dict((r["fee"], r) for r in self.R["fee_table"])
        gross_test = (G3 + G4) / 2
        self.assertAlmostEqual(rows[-1.0]["touch_test"][1], gross_test + 1.0, places=9)
        self.assertAlmostEqual(rows[2.0]["touch_test"][1], gross_test - 2.0, places=9)
        self.assertEqual(rows[2.0]["sym_pos"], 1)   # mean net at 2 bp = 3.75 - 2 > 0
        self.assertEqual(rows[2.0]["n_sym"], 1)

    def test_gap_detection_and_dedupe(self):
        g = self.R["gaps"]["X"]
        # ids received: 1,2,3,5,6 and 9 (a liquidation: not a fill, but its id is not a hole)
        self.assertEqual((g["n_ids"], g["holes"], g["missing"], g["dupes"]), (6, 2, 3, 1))
        self.assertEqual(g["trades"], 5)
        md = an.report(self.R)
        self.assertIn("成交 id 不连续：共缺 3 个 id", md)

    def test_weighting_diagnostic(self):
        d = self.R["diag"]
        deep = 0.12 / 99.98 * 1e4  # the 99.98 level of e2
        self.assertAlmostEqual(d["deep_w"], deep, places=9)
        self.assertEqual(d["n_fills"], 5)

    def test_report_renders(self):
        md = an.report(self.R)
        self.assertIn("## 0. 数据完整性", md)
        self.assertIn("## 3. 费率敏感性", md)
        self.assertIn("| X |", md)


class Procedures(unittest.TestCase):
    def test_holm(self):
        self.assertEqual(an.holm([0.01, 0.04, 0.03]), [0])
        self.assertEqual(sorted(an.holm([0.01, 0.02, 0.03])), [0, 1, 2])
        self.assertEqual(an.holm([0.2, 0.3]), [])

    def test_holm_step_down_by_hand(self):
        # sorted p: 0.005 <= .05/4, 0.01 <= .05/3, 0.03 > .05/2 -> stop; 0.04 not reached
        self.assertEqual(an.holm([0.01, 0.04, 0.03, 0.005]), [3, 0])

    def test_features_never_use_a_snapshot_at_or_after_the_trade(self):
        # A snapshot stamped at the trade time may already show the trade's effect.
        T = [10.0, 15.0, 20.0]
        self.assertEqual(an.before(T, 20.0), 1)
        self.assertEqual(an.before(T, 20.001), 2)
        self.assertIsNone(an.before(T, 10.0))
        self.assertIsNone(an.before([0.0], 12.5, maxage=12.0))

    def test_bonferroni_t(self):
        self.assertAlmostEqual(an.bonferroni_t(1), 1.6449, places=3)
        self.assertAlmostEqual(an.bonferroni_t(901), 3.87, places=2)

    def test_qcuts(self):
        self.assertEqual(an.qcuts([5, 1, 4, 2, 3, None], 5), [2, 3, 4, 5])

    def test_rule_search_counts(self):
        """Synthetic: 2 symbols x 400 events with no signal -> 0 rules pass Holm."""
        import random
        rnd = random.Random(7)
        ev = []
        for i in range(800):
            f = dict((k, rnd.gauss(0, 1)) for k in an.FEATS)
            f["fund_m"] = float(rnd.choice([-1, 1]))
            ev.append({"s": "A" if i % 2 else "B", "t": float(i * 30), "f": f,
                       "g60": rnd.gauss(-1, 5), "g300": rnd.gauss(-1, 5)})
        tr, te = ev[:480], ev[480:]
        RS = an.rule_search(tr, te, "g60", 2.0, min_n=50)
        # 8 features x 5 + fund 3 ; 36 pairs x 9 ; per symbol 1 + 9 x 3
        self.assertEqual(RS["n_rules"], 43 + 324 + 2 * 28)
        self.assertEqual(len(RS["passed"]), 0)


class LegacyReader(unittest.TestCase):
    def test_legacy_format(self):
        tmp = tempfile.mkdtemp(prefix="census-legacy-")
        try:
            write_gz(os.path.join(tmp, "tickers-20261111-05.ndjson.gz"), [
                {"t": 100.0, "srv": "1970-01-01T00:01:40.500Z", "r": [
                    ["PF_A", 1.0, 1.1, 5, 6, 1.05, "x", 1, 1.05, 1.04, 1e6, 1e-5, False, False],
                    ["PF_A", None, 1.1, 5, 6, 1.05, "x", 1, 1.05, 1.04, 1e6, 1e-5, False, False],
                    ["PF_B", 2.0, 2.2, 5, 6, 2.1, "x", 1, 2.1, 2.1, 1e6, 1e-5, True, False]]},
                {"t": 200.0, "srv": "1970-01-01T00:03:20Z", "r": [
                    ["PF_A", 1.0, 1.2, 5, 6, 1.05, "x", 1, 1.05, 1.04, 1e6, 1e-5, False, False]]}])
            write_gz(os.path.join(tmp, "trades-20261111-05.ndjson.gz"), [
                {"t": 150.0, "s": "PF_A", "gap": True, "tr": [
                    ["1970-01-01T00:02:00.25Z", 1.05, 3, "buy", "fill"],
                    ["1970-01-01T00:02:00.25Z", 1.05, 3, "buy", "fill"],
                    ["1970-01-01T00:02:01Z", 1.05, 3, "sell", "liquidation"]]}])
            before = sorted(os.listdir(tmp))
            ds = dsm.load_legacy_kraken(tmp)
            self.assertEqual(sorted(os.listdir(tmp)), before, "legacy reader must not write")
            self.assertEqual(ds.books["PF_A"].T, [100.5, 200.0])   # serverTime clock; bad row dropped
            self.assertNotIn("PF_B", ds.books)                      # suspended / no trades
            self.assertEqual(len(ds.trades["PF_A"]), 1)             # exact dupe + liquidation dropped
            self.assertEqual(ds.trades["PF_A"][0][:4], (120.25, 1.05, 3, "buy"))
            self.assertEqual(ds.legacy_flags["PF_A"], 1)
            ds2 = dsm.load_legacy_kraken(tmp, until=120.0)
            self.assertEqual(ds2.trades, {})
        finally:
            shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    unittest.main()

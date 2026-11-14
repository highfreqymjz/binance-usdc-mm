"""Offline tests for the venue adapters. No network: every HTTP call goes to a fake fetch.

Binance payloads are the official documentation examples (fixtures/SOURCES.md) or synthetic
variations of them built here; nothing in this file was checked against the live API.
"""
import copy
import json
import os
import shutil
import sys
import tempfile
import unittest
import urllib.parse

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

from venues import binance_usdm as bn  # noqa: E402
sys.path.insert(0, os.path.join(HERE, "..", "..", "..", "archive", "kraken"))
import kraken_futures as kr  # noqa: E402
from venues.common import Backoff, HourlyWriter, Response, State, VenueBlocked, iter_ndjson_gz  # noqa: E402

FX = os.path.join(HERE, "fixtures")


def fx(*p):
    root = FX
    if p[0] in {"kraken"}:
        root = os.path.join(HERE, "..", "..", "..", "archive", "kraken", "census")
    with open(os.path.join(root, *p)) as f:
        return json.load(f)


class FakeClock(object):
    def __init__(self, t=1_000_000.0):
        self.t = t
        self.slept = []

    def __call__(self):
        return self.t


class FakeStopper(object):
    def __init__(self, clock):
        self.clock = clock
        self.stopped = False

    def sleep(self, s):
        self.clock.slept.append(s)
        self.clock.t += max(0.0, s)

    def stop(self):
        self.stopped = True


def resp(obj, status=200, headers=None):
    return Response(status, headers or {}, json.dumps(obj).encode())


class TmpDir(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="census-test-")

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def read(self, venue, kind):
        d = os.path.join(self.tmp, venue)
        out = []
        for f in sorted(os.listdir(d)):
            if f.startswith(kind + "-"):
                out += list(iter_ndjson_gz(os.path.join(d, f)))
        return out


# ------------------------------------------------------------------ Binance parsing
class BinanceParse(unittest.TestCase):
    def test_book_join_doc_examples(self):
        book, prem = fx("binance", "bookTicker.json"), fx("binance", "premiumIndex.json")
        r = bn.parse_book(book, prem, {"BTCUSDT"}, lt=123.0)
        self.assertEqual(len(r), 1)
        r = r[0]
        self.assertEqual(r["b"], 4.0)
        self.assertEqual(r["a"], 4.000002)
        self.assertEqual(r["bq"], 431.0)
        self.assertEqual(r["aq"], 9.0)
        self.assertAlmostEqual(r["m"], 11793.63104562)
        self.assertAlmostEqual(r["i"], 11781.80495970)
        self.assertAlmostEqual(r["f"], 0.00038246)
        self.assertEqual(r["t"], 1597370495.002)     # premiumIndex.time stamps the snapshot
        self.assertEqual(r["bt"], 1589437530011)
        # array form (all symbols) filters to the wanted set -- synthetic second symbol
        b2 = dict(book, symbol="ETHUSDC")
        self.assertEqual([x["s"] for x in bn.parse_book([book, b2], [prem], {"ETHUSDC"}, 1.0)], ["ETHUSDC"])

    def test_aggtrades_doc_example(self):
        rows = fx("binance", "aggTrades.json")
        r = bn.parse_aggtrades("BTCUSDT", rows, lt=5.0)[0]
        self.assertEqual(r["id"], 26129)
        self.assertEqual((r["fi"], r["li"]), (27781, 27781))
        self.assertEqual(r["t"], 1498793709.153)
        self.assertEqual(r["p"], 0.01633102)
        self.assertEqual(r["q"], 4.70443515)
        self.assertEqual(r["side"], "sell")  # m=true: buyer is maker -> taker sold

    def test_exchange_info_filter(self):
        ei = fx("binance", "exchangeInfo.json")
        self.assertEqual(bn.weight_limit(ei), 2400)
        self.assertEqual(bn.usdc_perpetuals(ei), [])  # the doc example is a USDT contract
        # synthetic variants of the doc example
        s0 = ei["symbols"][0]
        mk = lambda **kw: dict(copy.deepcopy(s0), **kw)  # noqa: E731
        ei2 = dict(ei, symbols=[s0, mk(symbol="BTCUSDC", quoteAsset="USDC", marginAsset="USDC"),
                                mk(symbol="ETHUSDC_261225", quoteAsset="USDC", contractType="CURRENT_QUARTER"),
                                mk(symbol="XUSDC", quoteAsset="USDC", status="SETTLING"),
                                mk(symbol="ETHUSDC", quoteAsset="USDC")])
        self.assertEqual(bn.usdc_perpetuals(ei2), ["BTCUSDC", "ETHUSDC"])


# ------------------------------------------------------------------ Binance aggTrades paging
class FakeBinance(object):
    """Synthetic venue: trade ids 1..N appear over time; aggTrades honours fromId/limit."""

    def __init__(self, clock, n_initial=2500, per_second=40.0, drop_ids=(), statuses=()):
        self.clock = clock
        self.t0 = clock()
        self.n0 = n_initial
        self.rate = per_second
        self.drop = set(drop_ids)
        self.statuses = list(statuses)  # queued (status, headers) to return before succeeding
        self.calls = []
        self.weight_hdr = 0

    def n_now(self):
        return self.n0 + int((self.clock() - self.t0) * self.rate)

    def row(self, a):
        return {"a": a, "p": "100.0", "q": "1", "nq": "1", "f": a * 2, "l": a * 2 + 1,
                "T": int(1_700_000_000_000 + a * 10), "m": a % 2 == 0}

    def __call__(self, url):
        u = urllib.parse.urlparse(url)
        q = dict(urllib.parse.parse_qsl(u.query))
        self.calls.append((u.path, q))
        if self.statuses:
            st, h = self.statuses.pop(0)
            return Response(st, h, b'{"code":-1003,"msg":"Too many requests"}')
        self.weight_hdr += 20
        h = {"X-MBX-USED-WEIGHT-1M": str(self.weight_hdr)}
        if u.path == "/fapi/v1/aggTrades":
            n = self.n_now()
            lim = int(q.get("limit", 500))
            if "fromId" in q:
                ids = [a for a in range(int(q["fromId"]), n + 1) if a not in self.drop][:lim]
            else:
                ids = [a for a in range(1, n + 1) if a not in self.drop][-lim:]
            return resp([self.row(a) for a in ids], 200, h)
        raise AssertionError("unexpected path " + u.path)


class BinancePaging(TmpDir):
    def mk(self, fake, clock):
        st = FakeStopper(clock)
        w = HourlyWriter(self.tmp, "binance")
        s = State(os.path.join(w.dir, "state.json"))
        ad = bn.BinanceUsdm(fake, w, s, st, clock=clock, log=lambda *_: None, book_interval=0)
        ad.symbols = ["BTCUSDC"]
        return ad, st

    def test_no_miss_no_duplicate_while_trades_arrive(self):
        clock = FakeClock()
        fake = FakeBinance(clock, n_initial=2500, per_second=40.0)
        ad, _ = self.mk(fake, clock)
        first = fake.n_now()
        pages = 0
        while True:
            n, more = ad.poll_trades("BTCUSDC")
            pages += 1
            clock.t += 7.0  # new trades keep arriving between requests
            if pages > 3 and not more:
                break
            if pages > 50:
                self.fail("did not catch up")
        ids = [r["id"] for r in self.read("binance", "trades")]
        self.assertEqual(ids, sorted(set(ids)), "duplicates or disorder")
        self.assertEqual(ids[0], first, "starts at the latest trade at start-up")
        self.assertEqual(ids, list(range(ids[0], ids[-1] + 1)), "hole in collected ids")
        self.assertEqual(self.read("binance", "gaps"), [])
        # every paged request asked for fromId = last + 1 with the maximum page size
        froms = [int(q["fromId"]) for p, q in fake.calls if "fromId" in q]
        self.assertTrue(all(int(q["limit"]) == 1000 for p, q in fake.calls if "fromId" in q))
        self.assertEqual(froms[0], first)

    def test_resume_continues_from_state(self):
        clock = FakeClock()
        fake = FakeBinance(clock, n_initial=100, per_second=0.0)
        ad, _ = self.mk(fake, clock)
        ad.poll_trades("BTCUSDC")
        fake.n0 = 1700  # 1600 trades happen while we are down
        ad2, _ = self.mk(fake, clock)  # new process, same state.json
        for _ in range(3):
            ad2.poll_trades("BTCUSDC")
        ids = [r["id"] for r in self.read("binance", "trades")]
        self.assertEqual(ids, list(range(100, 1701)))

    def test_hole_is_recorded(self):
        clock = FakeClock()
        fake = FakeBinance(clock, n_initial=10, per_second=0.0)
        ad, _ = self.mk(fake, clock)
        ad.poll_trades("BTCUSDC")
        fake.n0 = 30
        fake.drop = {15, 16, 17}  # venue never returns these ids
        ad.poll_trades("BTCUSDC")
        g = self.read("binance", "gaps")
        self.assertEqual(len(g), 1)
        self.assertEqual((g[0]["from_id"], g[0]["to_id"], g[0]["missing"]), (15, 18, 3))
        self.assertEqual(ad.stats["missing_ids"], 3)

    def test_duplicates_from_overlapping_page_dropped(self):
        recs = [{"id": i, "t": float(i)} for i in (5, 6, 7, 8)]
        new, gaps, last = bn.contiguous("X", 6, recs, 0.0)
        self.assertEqual([r["id"] for r in new], [7, 8])
        self.assertEqual((gaps, last), ([], 8))


# ------------------------------------------------------------------ backoff / weight
class Backoffs(TmpDir):
    def test_policy(self):
        b = Backoff()
        self.assertEqual(b.delay_for(429, {"Retry-After": "7"}), 7.0)
        self.assertEqual(b.delay_for(429, {"retry-after": "7"}), 14.0)   # repeated -> doubles
        b.ok()
        self.assertEqual(b.delay_for(418, {}), 120.0)
        self.assertEqual(b.delay_for(418, {}), 240.0)
        b.ok()
        self.assertEqual(b.delay_for(429, {}), 60.0)
        b.ok()
        self.assertEqual([b.delay_for(503) for _ in range(8)], [1, 2, 4, 8, 16, 32, 60, 60])
        b.ok()
        self.assertEqual(b.delay_for(403), 30.0)

    def _adapter(self, fake, clock):
        st = FakeStopper(clock)
        w = HourlyWriter(self.tmp, "binance")
        ad = bn.BinanceUsdm(fake, w, State(os.path.join(w.dir, "s.json")), st, clock=clock,
                            log=lambda *_: None, book_interval=0)
        return ad

    def test_429_then_success_waits_retry_after(self):
        clock = FakeClock(600.0)
        fake = FakeBinance(clock, n_initial=5, per_second=0.0,
                           statuses=[(429, {"Retry-After": "11"}), (418, {"Retry-After": "300"})])
        ad = self._adapter(fake, clock)
        rows = ad.request("/fapi/v1/aggTrades", {"symbol": "X", "limit": 1}, 20)
        self.assertEqual(len(rows), 1)
        self.assertIn(11.0, clock.slept)
        self.assertIn(600.0, clock.slept)  # 418 Retry-After 300, doubled after a preceding 429
        self.assertEqual(ad.stats["throttled"], 2)

    def test_451_is_fatal_and_explained(self):
        clock = FakeClock()
        fake = FakeBinance(clock, statuses=[(451, {})])
        ad = self._adapter(fake, clock)
        with self.assertRaises(VenueBlocked) as cm:
            ad.request("/fapi/v1/exchangeInfo", None, 1)
        self.assertIn("451", str(cm.exception))
        self.assertIn("HTTP 451", str(cm.exception))
        self.assertEqual(len(fake.calls), 1, "must not retry a 451")

    def test_governor_local_budget(self):
        clock = FakeClock(60 * 1000 + 10.0)
        g = bn.WeightGovernor(limit=100, frac=0.5, clock=clock, sleep=lambda s: setattr(clock, "t", clock.t + s))
        for _ in range(2):
            g.acquire(20)          # 40 of 50
        self.assertEqual(g.waited, 0)
        g.acquire(20)              # would be 60 > 50 -> wait for the next minute
        self.assertAlmostEqual(clock.t, 60 * 1001 + 0.5)
        self.assertEqual(g.spent, 20)

    def test_governor_reads_header(self):
        clock = FakeClock(60 * 1000 + 1.0)
        g = bn.WeightGovernor(limit=2400, frac=0.5, clock=clock, sleep=lambda s: setattr(clock, "t", clock.t + s))
        g.acquire(5)
        g.observe({"x-mbx-used-weight-1m": "1190"})   # another process on this IP used weight
        g.acquire(20)
        self.assertGreaterEqual(clock.t, 60 * 1001)
        g.observe({"x-mbx-used-weight-1m": "5000"}, trust_header=False)  # bookTicker header ignored
        self.assertLess(g.hdr, 5000)

    def test_trade_interval_respects_budget(self):
        clock = FakeClock()
        ad = self._adapter(FakeBinance(clock), clock)
        ad.symbols = ["S%d" % i for i in range(30)]
        ad.book_interval = 5.0
        # budget 1200/min, book 15 per 5 s = 180/min, 1020/20 = 51 aggTrades calls/min
        self.assertAlmostEqual(ad.trade_interval("S0"), 30 * 60.0 / 51.0)


# ------------------------------------------------------------------ Kraken
class KrakenParse(unittest.TestCase):
    def test_tickers(self):
        d = fx("kraken", "tickers.json")
        self.assertEqual(kr.perpetuals_by_volume(d)[0:2], sorted(["PF_XBTUSD", "PF_XRPUSD"],
                         key=lambda s: -[x for x in d["tickers"] if x["symbol"] == s][0]["volumeQuote"]))
        recs = kr.parse_tickers(d, {"PF_XRPUSD"}, lt=1.0)
        self.assertEqual(len(recs), 1)
        x = [x for x in d["tickers"] if x["symbol"] == "PF_XRPUSD"][0]
        r = recs[0]
        self.assertEqual((r["b"], r["a"], r["bq"], r["aq"], r["m"], r["i"]),
                         (x["bid"], x["ask"], x["bidSize"], x["askSize"], x["markPrice"], x["indexPrice"]))
        self.assertEqual(r["f"], x["relativeFundingRate"])
        from venues.common import iso_to_epoch
        self.assertEqual(r["t"], iso_to_epoch(d["serverTime"]))

    def test_history_and_executions(self):
        h = fx("kraken", "history.json")
        recs = kr.parse_history("PF_XRPUSD", h, 1.0)
        self.assertEqual(len(recs), 5)
        self.assertEqual([r["id"] for r in recs], [int(x["sequence_id"]) for x in h["history"]])
        self.assertEqual([r["side"] for r in recs], [x["side"] for x in h["history"]])
        e = fx("kraken", "executions.json")
        ex = kr.parse_executions("PF_XRPUSD", e, 1.0)
        self.assertEqual(len(ex), e["len"])
        el = e["elements"][0]["event"]["Execution"]["execution"]
        self.assertEqual(ex[0]["side"], el["takerOrder"]["direction"].lower())
        self.assertEqual(ex[0]["to"], el["takerOrder"]["uid"])
        self.assertEqual(ex[0]["t"], el["timestamp"] / 1000.0)
        self.assertIsNone(ex[0]["id"])

    def test_iso(self):
        from venues.common import iso_to_epoch
        self.assertEqual(iso_to_epoch("1970-01-02T00:00:01.5Z"), 86401.5)
        self.assertAlmostEqual(iso_to_epoch("2026-11-11T21:08:04.855363239Z") % 1, 0.855363239, places=6)


class FakeKraken(object):
    """Synthetic /history (last 100) + executions for one symbol; sequence ids 1..n."""

    def __init__(self):
        self.n = 0
        self.calls = []

    def tr(self, i):
        return {"time": "2026-11-11T00:%02d:%02d.000Z" % (i // 60 % 60, i % 60), "trade_id": 1, "price": 1.0 + i * 1e-4,
                "size": 1, "side": "buy" if i % 2 else "sell", "type": "fill", "uid": "u%d" % i, "sequence_id": str(i)}

    def __call__(self, url):
        u = urllib.parse.urlparse(url)
        q = dict(urllib.parse.parse_qsl(u.query))
        self.calls.append((u.path, q))
        if u.path.endswith("/history"):
            lo = max(1, self.n - 99)
            return resp({"result": "success", "history": [self.tr(i) for i in range(self.n, lo - 1, -1)]})
        if u.path.endswith("/executions"):
            from venues.common import iso_to_epoch
            el = []
            for i in range(1, self.n + 1):
                ms = int(iso_to_epoch(self.tr(i)["time"]) * 1000)
                if int(q["since"]) <= ms < int(q["before"]):
                    el.append({"uid": "e%d" % i, "timestamp": ms, "event": {"Execution": {"execution": {
                        "uid": "u%d" % i, "timestamp": ms, "quantity": "1", "price": str(1.0 + i * 1e-4),
                        "takerOrder": {"uid": "t%d" % i, "direction": "Buy" if i % 2 else "Sell"}}}}})
            return resp({"elements": el, "len": len(el)})
        raise AssertionError(u.path)


class KrakenGap(TmpDir):
    def test_sequence_hole_triggers_backfill(self):
        clock = FakeClock()
        fake = FakeKraken()
        st = FakeStopper(clock)
        w = HourlyWriter(self.tmp, "kraken")
        ad = kr.KrakenFutures(fake, w, State(os.path.join(w.dir, "state.json")), st, clock=clock,
                              log=lambda *_: None, book_interval=0, max_rps=100)
        fake.n = 120
        ad.poll_trades("PF_X")            # ids 21..120
        fake.n = 150
        ad.poll_trades("PF_X")            # ids 121..150, no hole
        self.assertEqual(self.read("kraken", "gaps"), [])
        fake.n = 400
        ad.poll_trades("PF_X")            # /history only returns 301..400 -> hole 151..300
        g = self.read("kraken", "gaps")
        self.assertEqual(len(g), 1)
        self.assertEqual((g[0]["from_id"], g[0]["to_id"], g[0]["missing"]), (151, 301, 150))
        self.assertEqual(g[0]["backfilled"], 150)
        rows = self.read("kraken", "trades")
        uids = [r["uid"] for r in rows]
        self.assertEqual(len(uids), len(set(uids)), "duplicate between /history and backfill")
        self.assertEqual(sorted(int(u[1:]) for u in uids), list(range(21, 401)))
        self.assertTrue(all(r["id"] is None and r["src"] == "exec" for r in rows if 151 <= int(r["uid"][1:]) <= 300))

    def test_resume_does_not_rewrite_old_trades(self):
        """Regression: after a restart the 2nd poll must not re-write trades from before the stop."""
        clock = FakeClock()
        fake = FakeKraken()
        w = HourlyWriter(self.tmp, "kraken")

        def mk():
            return kr.KrakenFutures(fake, w, State(os.path.join(w.dir, "state.json")), FakeStopper(clock),
                                    clock=clock, log=lambda *_: None, book_interval=0, max_rps=100)
        fake.n = 100
        mk().poll_trades("PF_X")          # ids 1..100, then the process stops
        ad = mk()                         # restart: empty uid cache, state says last_id=100
        fake.n = 110
        ad.poll_trades("PF_X")
        fake.n = 120
        ad.poll_trades("PF_X")
        ids = [int(r["uid"][1:]) for r in self.read("kraken", "trades")]
        self.assertEqual(sorted(ids), list(range(1, 121)))
        self.assertEqual(self.read("kraken", "gaps"), [])

    def test_adaptive_interval(self):
        clock = FakeClock()
        ad = kr.KrakenFutures(None, HourlyWriter(self.tmp, "kraken"), State(os.path.join(self.tmp, "s.json")),
                              FakeStopper(clock), clock=clock, log=lambda *_: None)
        ad.rate["A"] = 10.0
        ad.rate["B"] = 0.1
        self.assertEqual(ad.trade_interval("A"), 4.0)   # 0.4 * 100 / 10
        self.assertEqual(ad.trade_interval("B"), 60.0)  # capped
        self.assertEqual(ad.trade_interval("C"), 10.0)  # unknown yet


if __name__ == "__main__":
    unittest.main()

"""Offline tests for record_l2.py and l2book.py. No network: the WebSocket transport is a fake.

Message fixtures in fixtures/l2/ are the documentation examples (see fixtures/SOURCES.md);
everything else here is synthetic and labelled as such.
"""
import asyncio
import decimal
import json
import os
import shutil
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

import l2book as lb  # noqa: E402
import record_l2 as rl  # noqa: E402

sys.path.insert(0, os.path.join(HERE, "..", "..", "..", "archive", "kraken"))
import recording_sources as frozen  # noqa: E402

FX = os.path.join(HERE, "fixtures", "l2")
D = decimal.Decimal


def raw(*p):
    root = FX
    if p[0] in {"kraken_futures", "kraken_spot"}:
        root = os.path.join(HERE, "..", "..", "..", "archive", "kraken", "census", "l2")
    with open(os.path.join(root, *p)) as f:
        return f.read()


def fx(*p):
    return json.loads(raw(*p))


def rec(msg, c=1, w=0, m=0):
    return {"c": c, "w": w, "m": m, "r": msg}


def mk(kind, c=1, **f):
    d = {"c": c, "w": 0, "m": 0, "mk": kind}
    d.update(f)
    return d


def snap(s, seq, bids, asks, t=1000):
    return {"feed": "book_snapshot", "product_id": s, "timestamp": t, "seq": seq, "tickSize": None,
            "bids": [{"price": p, "qty": q} for p, q in bids], "asks": [{"price": p, "qty": q} for p, q in asks]}


def delta(s, seq, side, p, q, t=1000):
    return {"feed": "book", "product_id": s, "side": side, "seq": seq, "price": p, "qty": q, "timestamp": t}


def trade(s, seq, side, p, q, t, uid=None):
    return {"feed": "trade", "product_id": s, "uid": uid or "u%d" % seq, "side": side, "type": "fill",
            "seq": seq, "time": t, "qty": q, "price": p}


def ticker(s, bid, ask, t):
    return {"feed": "ticker", "product_id": s, "bid": bid, "ask": ask, "time": t}


# ------------------------------------------------------------------ documentation fixtures
class DocFixtures(unittest.TestCase):
    def test_kraken_futures_book_snapshot_and_doc_delta(self):
        sn, de = fx("kraken_futures", "book_snapshot.json"), fx("kraken_futures", "book_delta.json")
        rep = lb.KFReplay([rec(fx("kraken_futures", "book_subscribed.json")), rec(sn), rec(de)])
        evs = list(rep)
        self.assertEqual([e.kind for e in evs], ["snapshot", "gap"])   # doc delta seq is not snapshot seq + 1
        b = rep.books["PF_XBTUSD"]
        self.assertEqual(b.best_bid(), 34892.5)
        self.assertEqual(b.best_ask(), 34911.5)
        self.assertEqual(b.top(2), ([(34892.5, 6385.0), (34892.0, 10924.0)], [(34911.5, 20598.0), (34912.0, 2300.0)]))
        self.assertEqual(evs[1].d, {"why": "seq", "expected": 326072250, "got": 326094134})
        self.assertFalse(rep.valid["PF_XBTUSD"])

    def test_kraken_futures_doc_delta_applies_when_contiguous(self):
        sn, de = fx("kraken_futures", "book_snapshot.json"), fx("kraken_futures", "book_delta.json")
        de["seq"] = sn["seq"] + 1          # synthetic: make the doc delta contiguous
        de["price"] = 34911.5              # remove the best ask (qty 0)
        rep = lb.KFReplay([rec(sn), rec(de)])
        evs = list(rep)
        self.assertEqual(evs[-1].kind, "delta")
        self.assertEqual(evs[-1].d, ("sell", 34911.5, 0.0, 20598.0))
        self.assertEqual(rep.books["PF_XBTUSD"].best_ask(), 34912.0)

    def test_kraken_futures_trades_ticker_heartbeat(self):
        rep = lb.KFReplay([rec(fx("kraken_futures", "trade_snapshot.json")), rec(fx("kraken_futures", "trade.json")),
                           rec(fx("kraken_futures", "ticker.json")), rec(fx("kraken_futures", "heartbeat.json")),
                           rec(fx("kraken_futures", "error.json"))])
        evs = list(rep)
        tr = [e for e in evs if e.kind == "trade"]
        self.assertEqual([e.d["seq"] for e in tr], [655507, 655508, 653355])   # snapshot sorted by seq
        self.assertTrue(tr[0].d["snap"])
        self.assertFalse(tr[2].d["snap"])
        self.assertEqual((tr[2].d["price"], tr[2].d["qty"], tr[2].d["side"], tr[2].t), (34969.5, 15000.0, "sell", 1612266317519))
        tk = [e for e in evs if e.kind == "ticker"][0]
        self.assertEqual((tk.d["markPrice"], tk.d["index"], tk.d["relative_funding_rate"]),
                         (21979.68641534714, 21984.54, -1.380384722222e-6))
        self.assertEqual(lb.exchange_times("kf", fx("kraken_futures", "heartbeat.json")),
                         [("heartbeat", None, 1534262350627 * 10 ** 6)])

    def test_kraken_futures_source_acks_and_errors(self):
        s = frozen.KrakenFutures(["PF_XBTUSD"])
        s.subscribe_msgs()
        self.assertEqual(s.expected_acks, 4)
        s.on_connect()
        self.assertEqual(s.check(fx("kraken_futures", "book_subscribed.json"), 0), [])
        self.assertEqual(s.acks, 1)
        out = s.check(fx("kraken_futures", "error.json"), 0)
        self.assertEqual(out[0][0], "sub_error")
        # a delta before any snapshot: gap + resubscribe the product's book
        out = s.check(fx("kraken_futures", "book_delta.json"), 10 ** 9)
        self.assertEqual([k for k, _ in out], ["gap", "resync"])
        self.assertEqual(s.outbox, [{"event": "unsubscribe", "feed": "book", "product_ids": ["PF_XBTUSD"]},
                                    {"event": "subscribe", "feed": "book", "product_ids": ["PF_XBTUSD"]}])

    def test_coinbase_doc_examples(self):
        s = frozen.Coinbase(["BTC-USD"])
        s.on_connect()
        s.check(fx("coinbase", "subscriptions.json"), 0)
        self.assertEqual(s.acks, 1)
        m = fx("coinbase", "match.json")
        self.assertEqual(s.check(m, 0), [])
        m2 = dict(m, trade_id=13)                    # synthetic: ids 11, 12 missing
        out = s.check(m2, 0)
        self.assertEqual(out, [("gap", {"kind": "trade_id", "s": "BTC-USD", "expected": 11, "got": 13})])
        hb = fx("coinbase", "heartbeat.json")        # last_trade_id 20 > 13: wait one heartbeat
        self.assertEqual(s.check(hb, 0), [])
        out = s.check(dict(hb, sequence=91), 0)
        self.assertEqual(out[0][1]["kind"], "heartbeat_trade_missing")
        self.assertEqual(lb.exchange_times("cb", fx("coinbase", "ticker.json")),
                         [("ticker", "ETH-USD", lb.iso_ns("2022-10-19T23:28:22.061769Z"))])
        self.assertEqual(lb.iso_ns("2022-10-19T23:28:22.061769Z") % 10 ** 9, 61769000)

    def test_coinbase_normalised_side_is_taker(self):
        tmp = tempfile.mkdtemp()
        try:
            w = rl.RawWriter(tmp, "cb", "1")
            w.write_line(10 ** 18, rl.encode_raw(1, 10 ** 18, 5, raw("coinbase", "match.json")))
            w.write_line(10 ** 18, rl.encode_raw(1, 10 ** 18, 6, raw("coinbase", "ticker.json")))
            w.close()
            rows = list(lb.iter_quotes_trades(tmp, "cb"))
            self.assertEqual(rows[0][0], "trade")
            self.assertEqual(rows[0][5]["side"], "buy")     # maker sold -> taker bought (docs)
            self.assertEqual(rows[1][0], "quote")
            self.assertEqual((rows[1][5]["bid"], rows[1][5]["ask"]), (1285.04, 1285.27))
        finally:
            shutil.rmtree(tmp)

    def test_kraken_spot_doc_examples(self):
        s = frozen.KrakenSpot(["MATIC/USD"])
        s.subscribe_msgs()
        self.assertEqual(s.expected_acks, 3)
        s.on_connect()
        s.check(fx("kraken_spot", "trade_subscribe_ack.json"), 0)
        s.check(fx("kraken_spot", "ticker_subscribe_ack.json"), 0)
        self.assertEqual(s.acks, 2)
        self.assertEqual(s.check(fx("kraken_spot", "trade_snapshot.json"), 0), [])
        self.assertEqual(s.last_tid["MATIC/USD"], 4665847)
        out = s.check(fx("kraken_spot", "trade_update.json"), 0)      # 4665906: 58 ids missing
        self.assertEqual(out, [("gap", {"kind": "trade_id", "s": "MATIC/USD", "expected": 4665848, "got": 4665906})])
        for name in ("heartbeat", "pong", "status", "ticker_snapshot", "ticker_update"):
            self.assertEqual(s.check(fx("kraken_spot", name + ".json"), 0), [])
        t = lb.exchange_times("ks", fx("kraken_spot", "ticker_update.json"))
        self.assertEqual(t, [("ticker", "ALGO/USD", lb.iso_ns("2023-09-25T09:04:31.742648Z"))])

    def test_kraken_spot_checksum_guide_example(self):
        d = fx("kraken_spot", "checksum_guide_snapshot.json")["data"][0]
        for side in ("bids", "asks"):
            for lv in d[side]:
                lv["price"], lv["qty"] = D(lv["price"]), D(lv["qty"])
        b = lb.KrakenSpotBook(10)
        b.apply(d, snapshot=True)
        self.assertEqual(b.checksum(), 3310070434)
        self.assertEqual(b.checksum(), d["checksum"])

    def test_kraken_spot_book_doc_example_parses(self):
        # The book page's example prints prices without the pair's trailing zeros (e.g.
        # 0.566), so its checksum cannot be reproduced from the text; we only parse it. The
        # live feed keeps them (0.00000000) and the live checksum check passed (README).
        d = json.loads(raw("kraken_spot", "book_snapshot.json"), parse_float=D)["data"][0]
        b = lb.KrakenSpotBook(10)
        b.apply(d, snapshot=True)
        bids, asks = b.top(10)
        self.assertEqual((bids[0][0], asks[0][0]), (D("0.5666"), D("0.5668")))
        u = json.loads(raw("kraken_spot", "book_update.json"), parse_float=D)["data"][0]
        b.apply(u)
        self.assertEqual(b.bids[D("0.5657")], D("1098.3947558"))
        self.assertEqual(len(b.bids), 10)

    def test_kraken_spot_live_checksum_check_and_resync(self):
        g = fx("kraken_spot", "checksum_guide_snapshot.json")
        # synthetic: the guide's snapshot with its decimal strings written as JSON numbers,
        # the way the live feed sends them
        text = json.dumps(g)
        for side in ("bids", "asks"):
            for lv in g["data"][0][side]:
                text = text.replace('"price": "%s"' % lv["price"], '"price": %s' % lv["price"])
                text = text.replace('"qty": "%s"' % lv["qty"], '"qty": %s' % lv["qty"])
        s = frozen.KrakenSpot(["BTC/USD"])
        s.on_connect()
        self.assertEqual(s.check(json.loads(text), 0, text), [])
        upd = '{"channel":"book","type":"update","data":[{"symbol":"BTC/USD","bids":[],"asks":[{"price":45285.2,"qty":0.00000000}],"checksum":1,"timestamp":"2023-10-06T17:35:55.440295Z"}]}'
        out = s.check(json.loads(upd), 10 ** 9, upd)
        self.assertEqual([k for k, _ in out], ["gap", "resync"])
        self.assertEqual(out[0][1]["kind"], "book_checksum")
        self.assertEqual(s.outbox[1]["params"], {"channel": "book", "symbol": ["BTC/USD"], "depth": 10})


# ------------------------------------------------------------------ storage format
class Storage(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="l2-test-")

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_verbatim_and_multiline_payloads_roundtrip(self):
        one = '{"feed":"heartbeat","time":1534262350627}'
        multi = raw("kraken_futures", "heartbeat.json")      # pretty-printed doc text
        self.assertEqual(rl.encode_raw(3, 7, 8, one), '{"c":3,"w":7,"m":8,"r":%s}\n' % one)
        self.assertIn('"rs":', rl.encode_raw(3, 7, 8, multi))
        w = rl.RawWriter(self.tmp, "kf", "42")
        t = 1794528000 * 10 ** 9      # 2026-11-13 00:00 UTC
        w.write_line(t, rl.encode_raw(1, t, 1, one))
        w.write_line(t + 3600 * 10 ** 9, rl.encode_raw(1, t + 3600 * 10 ** 9, 2, multi))
        w.write_line(t + 3600 * 10 ** 9, rl.encode_marker(1, t + 3600 * 10 ** 9, 3, "gap", {"kind": "x"}))
        w.close()
        files = [os.path.basename(p) for p in lb.list_files(self.tmp, "kf")]
        self.assertEqual(files, ["kf-20261113-00-r42.ndjson.gz", "kf-20261113-01-r42.ndjson.gz"])
        recs = list(lb.iter_records(self.tmp, "kf"))
        self.assertEqual(recs[0]["r"], json.loads(one))
        self.assertEqual(recs[1]["r"], {"feed": "heartbeat", "time": 1534262350627})
        self.assertEqual(recs[2]["mk"], "gap")

    def test_truncated_file_keeps_flushed_lines(self):
        w = rl.RawWriter(self.tmp, "kf", "1")
        t = 1794528000 * 10 ** 9
        for i in range(100):
            w.write_line(t, rl.encode_raw(1, t, i, '{"feed":"heartbeat","time":%d}' % i))
        w.flush()
        p = w.files[0]
        w.fh.fileobj.flush()
        size = os.path.getsize(p)
        w.write_line(t, rl.encode_raw(1, t, 100, '{"feed":"heartbeat","time":100}'))
        w.close()
        with open(p, "r+b") as f:     # simulate a crash: lose everything after the sync flush
            f.truncate(size)
        self.assertEqual(len(list(lb.iter_records(self.tmp, "kf"))), 100)

    def test_parse_duration(self):
        self.assertEqual(rl.parse_duration("3m"), 180)
        self.assertEqual(rl.parse_duration("120h"), 432000)
        self.assertEqual(rl.parse_duration("90"), 90)


# ------------------------------------------------------------------ book rebuild (synthetic)
S = "PF_TEST"


class Rebuild(unittest.TestCase):
    def test_consistency_with_ticker_and_no_cross(self):
        recs = [rec(snap(S, 10, [(100, 5), (99, 3)], [(101, 4), (102, 6)], t=1000)),
                rec(ticker(S, 100, 101, 1000)),
                # a price move as per-level deltas with one timestamp: transiently crossed
                rec(delta(S, 11, "buy", 101.5, 2, t=1100)),
                rec(delta(S, 12, "sell", 101, 0, t=1100)),
                rec(delta(S, 13, "sell", 102, 0, t=1100)),
                rec(delta(S, 14, "sell", 103, 1, t=1100)),
                rec(ticker(S, 101.5, 103, 1150)),
                rec(delta(S, 15, "buy", 99, 0, t=1200)),
                rec(ticker(S, 100, 101, 1190))]          # stale ticker: matches only within the window
        rep = lb.KFReplay(recs)
        c = lb.Consistency(tol_ms=1000)
        crossed_any = 0
        for ev in rep:
            c.feed(ev, rep)
            b = rep.books[S]
            if ev.kind == "delta" and b.best_ask() is not None and b.best_bid() >= b.best_ask():
                crossed_any += 1
        n = c.finish()
        self.assertEqual(crossed_any, 1)                 # transient, inside the 1100 batch
        self.assertEqual(n.get("crossed", 0), 0)               # settled states never crossed
        self.assertEqual(n["tickers"], 3)
        self.assertEqual(n["at_arrival"], 2)
        self.assertEqual(n["window"], 3)
        self.assertEqual(rep.top(S, 5), ([(101.5, 2.0), (100.0, 5.0)], [(103.0, 1.0)]))

    def test_gap_invalidates_until_next_snapshot(self):
        recs = [rec(snap(S, 10, [(100, 5)], [(101, 4)])),
                rec(delta(S, 11, "buy", 100, 6)),
                rec(delta(S, 13, "buy", 100, 7)),        # 12 missing
                rec(delta(S, 14, "buy", 100, 8)),        # ignored: book invalid
                rec(snap(S, 20, [(100, 9)], [(101, 4)])),
                rec(delta(S, 21, "buy", 100, 10))]
        rep = lb.KFReplay(recs)
        kinds = [e.kind for e in rep]
        self.assertEqual(kinds, ["snapshot", "delta", "gap", "snapshot", "delta"])
        self.assertEqual(rep.stats["deltas_skipped"], 1)
        self.assertEqual(rep.books[S].qty("buy", 100), 10)
        self.assertTrue(rep.valid[S])

    def test_reconnect_marker_invalidates_and_trades_dedupe(self):
        t1 = trade(S, 5, "buy", 101, 1, 1000)
        recs = [rec(snap(S, 10, [(100, 5)], [(101, 4)])),
                rec(t1),
                mk("disconnect"), mk("connect", c=2),
                rec(delta(S, 11, "buy", 100, 6), c=2),          # before the new snapshot: skipped
                rec({"feed": "trade_snapshot", "product_id": S, "trades": [t1, trade(S, 6, "sell", 100, 2, 1500)]}, c=2)]
        rep = lb.KFReplay(recs)
        evs = list(rep)
        self.assertFalse(rep.valid[S])
        trades = [e for e in evs if e.kind == "trade"]
        self.assertEqual([e.d["seq"] for e in trades], [5, 6])
        self.assertEqual(rep.stats["dup_trades"], 1)
        self.assertEqual(rep.stats["deltas_skipped"], 1)


# ------------------------------------------------------------------ queue estimate (hand-computed)
class Queue(unittest.TestCase):
    def test_trades_reduce_ahead_then_fill(self):
        q = lb.QueueEstimate("buy", 100, 5, t=0, level=10)
        q.on_trade(1, 100, 4, "sell")          # ahead 10 -> 6
        q.on_level(2, 6)                       # the book shows the trade: no cancel
        self.assertEqual((q.ahead, q.filled, q.behind()), (6, 0, 0))
        q.on_trade(3, 100, 8, "sell")          # 6 ahead consumed, 2 reach us
        self.assertEqual((q.ahead, q.filled), (0, 2))
        q.on_trade(4, 100, 1, "buy")           # taker buy does not hit bids
        q.on_trade(5, 101, 1, "sell")          # sell above our bid: not at our price, ignored
        self.assertEqual(q.filled, 2)
        q.on_trade(6, 100, 10, "sell")
        self.assertEqual(q.filled, 5)
        self.assertTrue(q.done)

    def test_cancels_charged_to_behind_first(self):
        q = lb.QueueEstimate("sell", 101, 1, t=0, level=10, match_ms=250)
        q.on_level(100, 15)                    # 5 join behind us
        self.assertEqual(q.behind(), 5)
        q.on_level(200, 12)                    # -3, no trade: cancellation
        q.finish(200)                          # after the match window
        self.assertEqual((q.ahead, q.behind()), (10, 2))   # all from behind
        q.on_level(600, 4)                     # -8: only 2 can be behind -> 6 from ahead
        q.finish(600)
        self.assertEqual((q.ahead, q.behind()), (4, 0))
        self.assertEqual(q.filled, 0)

    def test_decrease_before_trade_is_matched(self):
        q = lb.QueueEstimate("buy", 100, 1, t=0, level=10)
        q.on_level(100, 7)                     # book delta arrives first
        q.on_trade(150, 100, 3, "sell")        # the trade that explains it, 50 ms later
        q.finish(150)
        self.assertEqual((q.ahead, q.behind(), q.filled), (7, 0, 0))

    def test_unmatched_trade_netted_into_increase(self):
        q = lb.QueueEstimate("buy", 100, 1, t=0, level=10)
        q.on_trade(10, 100, 3, "sell")         # ahead 7
        q.on_level(20, 12)                     # net +2 = -3 trade + 5 new orders
        self.assertEqual(q.ahead, 7)
        q.finish(20)                           # window over: behind = 12 - 7
        self.assertEqual(q.behind(), 5)

    def test_trade_arriving_late_is_not_double_counted(self):
        # live order of arrival: the book delta first, the trade message ~0.7 s later
        # (receive time); the exchange timestamps of both are equal. Nobody behind us.
        def run(window):
            q = lb.QueueEstimate("buy", 100, 1, t=0, level=10, match_ms=window)
            q.on_level(2000, 6, rx=2050)           # the trade's decrease (4) arrives first
            q.on_level(2600, 6, rx=2600)           # other activity moves receive time on
            q.on_trade(2000, 100, 4, "sell", rx=2750)
            q.finish(2750)
            return q.ahead
        self.assertEqual(run(2000), 6)             # matched: 10 - 4
        # a window shorter than the arrival lag charges the decrease as a cancellation
        # (nobody behind -> from ahead) and then the trade again: 4 counted twice
        self.assertEqual(run(250), 2)

    def test_trade_through_our_price_fills_completely(self):
        q = lb.QueueEstimate("buy", 100, 3, t=0, level=50)
        q.on_trade(10, 99.5, 0.1, "sell")
        self.assertEqual(q.filled, 3)
        self.assertEqual(q.fill_events, [(10, 3, "through")])

    def test_estimate_queue_on_replay(self):
        recs = [rec(snap(S, 10, [(100, 5), (99, 3)], [(101, 4)], t=1000)),
                rec(delta(S, 11, "buy", 100, 7, t=1010)),           # +2 behind us after we join at 1005?
                rec(trade(S, 1, "sell", 100, 6, 1020)),
                rec(delta(S, 12, "buy", 100, 1, t=1021)),
                rec(trade(S, 2, "sell", 100, 2, 1030)),
                rec(delta(S, 13, "buy", 100, 0, t=1031))]
        rep = lb.KFReplay(recs)
        qe, status = lb.estimate_queue(iter(rep), rep, S, "buy", 100, 1, t0=1000)
        # join at the snapshot (t=1000) behind 5; +2 joins behind; trade 6: ahead 0, 1 fills us
        self.assertEqual(status, "filled")
        self.assertEqual(qe.fill_events, [(1020, 1.0, "queue")])
        rep = lb.KFReplay(recs)
        self.assertEqual(lb.estimate_queue(iter(rep), rep, S, "buy", 101, 1, t0=1000), (None, "marketable"))
        # the same order through the one-pass driver, plus one at 99 that never fills
        res = lb.estimate_many(lb.KFReplay(recs), S, [(1000, "buy", None, 1), (1000, "buy", 99, 1)], horizon_ms=10 ** 6)
        got = sorted((p, st, qe.filled if qe else None) for _, _, p, qe, st in res)
        self.assertEqual(got, [(99, "end", 0.0), (100, "filled", 1.0)])


# ------------------------------------------------------------------ recorder with a fake transport
class FakeWS(object):
    def __init__(self, script):
        self.script = list(script)
        self.sent = []
        self.closed = False

    async def send(self, s):
        self.sent.append(json.loads(s))

    async def recv(self):
        while True:
            if self.closed:
                raise ConnectionError("closed")
            if self.script:
                x = self.script.pop(0)
                if isinstance(x, Exception):
                    raise x
                if isinstance(x, float):
                    await asyncio.sleep(x)
                    continue
                return x if isinstance(x, str) else json.dumps(x)
            await asyncio.sleep(0.005)

    async def close(self):
        self.closed = True


class Clocks(object):
    """Synthetic clocks: mono follows the real loop; wall = mono + offset (tests move offset)."""

    def __init__(self):
        import time
        self._t = time.monotonic_ns
        self.offset = 1794528000 * 10 ** 9
        self.mono_extra = 0

    def mono(self):
        return self._t() + self.mono_extra

    def wall(self):
        return self._t() + self.offset


def fast_backoff():
    return rl.Backoff(base=0.01, cap=0.05, rng=lambda: 0.5)


class RecorderFake(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="l2-rec-")

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def records(self, src):
        return list(lb.iter_records(self.tmp, src))

    def run_rec(self, sources, connect, until, clocks=None, **kw):
        clocks = clocks or Clocks()
        r = rl.Recorder(sources, self.tmp, connect=connect, wall=clocks.wall, mono=clocks.mono, run_id="1",
                        tick_s=0.01, stale_s=kw.pop("stale_s", 30.0), log=lambda s: None,
                        backoff_factory=fast_backoff, min_free_gb=0, **kw)

        async def go():
            task = asyncio.ensure_future(r.run())
            await until(r, clocks)
            r.stop("test")
            return await asyncio.wait_for(task, 5)
        return r, asyncio.run(go())

    def test_reconnect_marks_and_trade_gap_across_connections(self):
        acks = [{"event": "subscribed", "feed": f, "product_ids": [S]} for f in ("book", "trade", "ticker")] + \
               [{"event": "subscribed", "feed": "heartbeat"}]
        conns = [FakeWS([{"event": "info", "version": 1}] + acks + [
                    {"feed": "trade_snapshot", "product_id": S, "trades": [trade(S, 5, "buy", 1, 1, 1)]},
                    trade(S, 6, "buy", 1, 1, 2), ConnectionError("reset by peer")]),
                 FakeWS(acks + [{"feed": "trade_snapshot", "product_id": S, "trades": [trade(S, 9, "buy", 1, 1, 3)]}])]
        made = []

        async def connect(url, ping):
            ws = conns[len(made)]
            made.append(ws)
            return ws

        async def until(r, c):
            for _ in range(500):
                if len(made) == 2 and not conns[1].script:
                    break
                await asyncio.sleep(0.01)
            await asyncio.sleep(0.05)
        src = frozen.KrakenFutures([S])
        r, reason = self.run_rec([src], connect, until)
        self.assertEqual(reason, "test")
        recs = self.records("kf")
        marks = [x["mk"] for x in recs if "mk" in x]
        self.assertEqual(marks[:4], ["start", "connect", "subscribe_sent", "subscribed"])
        self.assertIn("reconnect_wait", marks)
        self.assertEqual(marks.count("connect"), 2)
        self.assertEqual(marks[-2:], ["disconnect", "end"])
        gaps = [x for x in recs if x.get("mk") == "gap"]
        self.assertEqual([(g["kind"], g["expected"], g["got"]) for g in gaps], [("trade_seq_reconnect", 7, 9)])
        disc = [x for x in recs if x.get("mk") == "disconnect"][0]
        self.assertIn("reset by peer", disc["reason"])
        self.assertEqual(sorted(set(x["c"] for x in recs if "r" in x)), [1, 2])
        self.assertEqual(src.stats["reconnects"], 1)
        self.assertEqual(conns[0].sent[0], {"event": "subscribe", "feed": "book", "product_ids": [S]})

    def test_sleep_wake_clock_jump_reconnects(self):
        made = []

        async def connect(url, ping):
            ws = FakeWS([{"type": "subscriptions", "channels": []}])
            made.append(ws)
            return ws

        async def until(r, c):
            for _ in range(300):
                if made:
                    break
                await asyncio.sleep(0.01)
            await asyncio.sleep(0.05)
            c.offset += 3600 * 10 ** 9          # wall clock jumps 1 h, monotonic does not (macOS sleep)
            for _ in range(300):
                if len(made) >= 2:
                    break
                await asyncio.sleep(0.01)
            await asyncio.sleep(0.05)
        r, _ = self.run_rec([frozen.Coinbase(["BTC-USD"])], connect, until)
        recs = self.records("cb")
        jumps = [x for x in recs if x.get("mk") == "clock_jump"]
        self.assertEqual(len(jumps), 1)
        self.assertGreater(jumps[0]["d_wall_s"] - jumps[0]["d_mono_s"], 3500)
        disc = [x for x in recs if x.get("mk") == "disconnect"]
        self.assertTrue(disc[0]["reason"].startswith("kick: clock_jump"))
        self.assertGreaterEqual(len(made), 2)
        # the files are split by wall-clock hour: the jump moved writing into the next hour
        self.assertEqual(len(lb.list_files(self.tmp, "cb")), 2)

    def test_stale_connection_is_dropped(self):
        made = []

        async def connect(url, ping):
            ws = FakeWS([{"type": "subscriptions", "channels": []}])
            made.append(ws)
            return ws

        async def until(r, c):
            for _ in range(300):
                if len(made) >= 2:
                    break
                await asyncio.sleep(0.01)
        self.run_rec([frozen.Coinbase(["BTC-USD"])], connect, until, stale_s=0.1)
        marks = [x["mk"] for x in self.records("cb") if "mk" in x]
        self.assertIn("stale", marks)

    def test_http_4xx_stops_source_without_retry(self):
        calls = []

        async def connect(url, ping):
            calls.append(url)
            raise rl.Rejected(429)

        async def until(r, c):
            await asyncio.sleep(0.2)
        r, reason = self.run_rec([frozen.KrakenSpot(["BTC/USD"])], connect, until)
        self.assertEqual(len(calls), 1)
        self.assertEqual(reason, "all_rejected")
        marks = [x for x in self.records("ks") if "mk" in x]
        self.assertEqual([x["mk"] for x in marks], ["start", "connect", "rejected", "end"])
        self.assertEqual(marks[2]["status"], 429)

    def test_resync_is_sent_on_book_gap(self):
        ws = FakeWS([{"event": "subscribed", "feed": "book", "product_ids": [S]},
                     snap(S, 10, [(1, 1)], [(2, 1)]), delta(S, 12, "buy", 1, 2)])

        async def connect(url, ping):
            return ws

        async def until(r, c):
            for _ in range(300):
                if len(ws.sent) >= 6:
                    break
                await asyncio.sleep(0.01)
        self.run_rec([frozen.KrakenFutures([S])], connect, until)
        self.assertEqual(ws.sent[4:6], [{"event": "unsubscribe", "feed": "book", "product_ids": [S]},
                                        {"event": "subscribe", "feed": "book", "product_ids": [S]}])
        marks = [x for x in self.records("kf") if x.get("mk") in ("gap", "resync")]
        self.assertEqual([(x["mk"], x.get("kind")) for x in marks], [("gap", "book_seq"), ("resync", None)])


    def test_lagging_connection_is_replaced(self):
        made = []

        async def connect(url, ping):
            n = len(made)
            hb = []
            for i in range(40):     # synthetic heartbeats: 20 s old on the first connection only
                hb += [0.005, {"feed": "heartbeat", "time": None, "lag": 20000 if n == 0 else 0}]
            ws = FakeWS([{"event": "subscribed", "feed": "heartbeat"}] + hb)
            made.append(ws)
            return ws
        clocks = Clocks()
        orig = FakeWS.recv

        async def recv(ws):          # stamp heartbeats with the synthetic exchange time
            x = await orig(ws)
            d = json.loads(x)
            if "lag" in d:
                d["time"] = clocks.wall() // 10 ** 6 - d.pop("lag")
                return json.dumps(d)
            return x
        FakeWS.recv = recv
        try:
            async def until(r, c):
                for _ in range(300):
                    if len(made) >= 2:
                        break
                    await asyncio.sleep(0.01)
                await asyncio.sleep(0.05)
            r, _ = self.run_rec([frozen.KrakenFutures([])], connect, until, clocks=clocks, lag_s=5.0, lag_hold_s=0.05)
        finally:
            FakeWS.recv = orig
        recs = self.records("kf")
        lag = [x for x in recs if x.get("mk") == "lag"]
        self.assertEqual(len(lag), 1)
        self.assertGreater(lag[0]["lag_s"], 19)
        self.assertEqual([x["reason"] for x in recs if x.get("mk") == "disconnect"][0], "lag")
        self.assertGreaterEqual(len(made), 2)

    def test_process_pause_writes_stall_marker_without_reconnect(self):
        # SIGSTOP/SIGCONT: wall and monotonic both advance by the pause (synthetic 5 s)
        made = []

        async def connect(url, ping):
            ws = FakeWS([{"type": "subscriptions", "channels": []}])
            made.append(ws)
            return ws

        async def until(r, c):
            for _ in range(300):
                if made:
                    break
                await asyncio.sleep(0.01)
            await asyncio.sleep(0.05)
            c.offset += 5 * 10 ** 9
            c.mono_extra += 5 * 10 ** 9
            await asyncio.sleep(0.1)
        r, _ = self.run_rec([frozen.Coinbase(["BTC-USD"])], connect, until, stall_s=1.0)
        recs = self.records("cb")
        stalls = [x for x in recs if x.get("mk") == "stall"]
        self.assertEqual(len(stalls), 1)
        self.assertGreater(stalls[0]["d_mono_s"], 4.9)
        self.assertEqual([x for x in recs if x.get("mk") == "clock_jump"], [])
        self.assertEqual(len(made), 1)

    def test_crashed_source_task_is_logged_and_others_end_cleanly(self):
        class BadWriter(rl.RawWriter):
            def write_line(self, w, line):
                if '"mk":"connect"' in line:
                    raise OSError(28, "No space left on device")
                rl.RawWriter.write_line(self, w, line)
        logs = []

        async def connect(url, ping):
            return FakeWS([{"type": "subscriptions", "channels": []}])
        bad = BadWriter(self.tmp, "ks", "1")
        good = rl.RawWriter(self.tmp, "cb", "1")
        clocks = Clocks()
        r = rl.Recorder([frozen.KrakenSpot(["BTC/USD"]), frozen.Coinbase(["BTC-USD"])], self.tmp, connect=connect,
                        wall=clocks.wall, mono=clocks.mono, run_id="1", tick_s=0.01, log=logs.append,
                        backoff_factory=fast_backoff, min_free_gb=0, writers={"ks": bad, "cb": good})

        async def go():
            task = asyncio.ensure_future(r.run())
            await asyncio.sleep(0.2)
            r.stop("test")
            return await asyncio.wait_for(task, 5)
        self.assertEqual(asyncio.run(go()), "test")
        self.assertIn("ks", r.crashed)
        self.assertTrue(any("crashed" in x and "No space" in x for x in logs))
        self.assertEqual([x["mk"] for x in self.records("cb") if "mk" in x][-1], "end")


class BackoffTest(unittest.TestCase):
    def test_exponential_capped_and_reset(self):
        b = rl.Backoff(base=1, cap=8, stable_s=60, rng=lambda: 0.5)
        self.assertEqual([b.next() for _ in range(5)], [1, 2, 4, 8, 8])
        b.connected_for(10)
        self.assertEqual(b.next(), 8)
        b.connected_for(61)
        self.assertEqual(b.next(), 1)


# ------------------------------------------------------------------ added by review (mutation gaps)
class ReviewGaps(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="l2-review-")

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_hourly_roll_finalises_the_previous_file(self):
        # without a flush: every line of hour 00 must survive the roll to hour 01, and the
        # closed file must be a complete gzip stream (trailer written)
        w = rl.RawWriter(self.tmp, "kf", "7")
        t = 1794528000 * 10 ** 9
        for i in range(2000):
            w.write_line(t, rl.encode_raw(1, t, i, '{"feed":"heartbeat","time":%d}' % i))
        w.write_line(t + 3600 * 10 ** 9, rl.encode_raw(1, t + 3600 * 10 ** 9, 2000, '{"feed":"heartbeat","time":2000}'))
        first = w.files[0]
        import gzip
        with gzip.open(first, "rt") as f:
            self.assertEqual(len(f.read().splitlines()), 2000)   # raises EOFError if not closed
        w.close()
        self.assertEqual(len(list(lb.iter_records(self.tmp, "kf"))), 2001)

    def test_kraken_spot_book_truncates_worst_levels_on_both_sides(self):
        b = lb.KrakenSpotBook(2)
        b.apply({"bids": [{"price": D("99"), "qty": D("1")}, {"price": D("98"), "qty": D("1")}],
                 "asks": [{"price": D("101"), "qty": D("1")}, {"price": D("102"), "qty": D("1")}]}, snapshot=True)
        b.apply({"bids": [{"price": D("99.5"), "qty": D("1")}], "asks": [{"price": D("100.5"), "qty": D("1")}]})
        self.assertEqual(sorted(b.bids), [D("99"), D("99.5")])
        self.assertEqual(sorted(b.asks), [D("100.5"), D("101")])

    def test_kraken_futures_trade_seq_gap_within_a_connection(self):
        s = frozen.KrakenFutures([S])
        s.on_connect()
        self.assertEqual(s.check({"feed": "trade_snapshot", "product_id": S, "trades": [trade(S, 5, "buy", 1, 1, 1)]}, 0), [])
        self.assertEqual(s.check(trade(S, 6, "buy", 1, 1, 2), 0), [])
        out = s.check(trade(S, 9, "buy", 1, 1, 3), 0)
        self.assertEqual(out, [("gap", {"kind": "trade_seq", "s": S, "expected": 7, "got": 9})])
        self.assertEqual(s.check(trade(S, 8, "buy", 1, 1, 3), 0), [])   # late, not a new gap

    def test_trade_executed_before_placement_is_not_counted(self):
        # live arrival order: the book delta for a 4-lot trade at t=1000, we join at t=1005
        # (level already 6), then the trade message (exchange time 1000) arrives 0.7 s later.
        recs = [rec(snap(S, 10, [(100, 10)], [(101, 4)], t=990), w=990 * 10 ** 6),
                rec(delta(S, 11, "buy", 100, 6, t=1000), w=1050 * 10 ** 6),
                rec(ticker(S, 100, 101, 1005), w=1060 * 10 ** 6),
                rec(trade(S, 1, "sell", 100, 4, 1000), w=1750 * 10 ** 6),
                rec(trade(S, 2, "sell", 99, 1, 1001), w=1760 * 10 ** 6)]   # through, also before
        rep = lb.KFReplay(recs)
        qe, status = lb.estimate_queue(iter(rep), rep, S, "buy", 100, 1, t0=1005)
        self.assertEqual(status, "end")
        self.assertEqual((qe.ahead, qe.filled), (6, 0))
        res = lb.estimate_many(lb.KFReplay(recs), S, [(1005, "buy", 100, 1)], horizon_ms=10 ** 6)
        self.assertEqual([(st, q.ahead, q.filled) for _, _, _, q, st in res], [("end", 6, 0)])

    def test_block_and_termination_trades_do_not_move_the_queue(self):
        q = lb.QueueEstimate("buy", 100, 1, t=0, level=5)
        q.on_trade(10, 99, 50, "sell", ttype="block")
        q.on_trade(11, 100, 50, "sell", ttype="termination")
        self.assertEqual((q.ahead, q.filled), (5, 0))
        q.on_trade(12, 100, 2, "sell", ttype="liquidation")
        self.assertEqual(q.ahead, 3)
        recs = [rec(snap(S, 10, [(100, 5)], [(101, 4)], t=1000)),
                rec(dict(trade(S, 1, "sell", 99, 9, 1010), type="block"))]
        rep = lb.KFReplay(recs)
        self.assertEqual(lb.estimate_queue(iter(rep), rep, S, "buy", 100, 1, t0=1000)[1], "end")


if __name__ == "__main__":
    unittest.main()


# ------------------------------------------------------------------ Binance USD-M (offline only)
BN_EXCERPT = os.path.join(FX, "bn-20261113-03-r1794538881-DOGEUSDC-excerpt.ndjson.gz")


def bn_depth(s, U, u, pu, b=(), a=(), E=1000):
    return {"stream": s.lower() + "@depth@100ms",
            "data": {"e": "depthUpdate", "E": E, "T": E, "s": s, "U": U, "u": u, "pu": pu,
                     "b": [list(x) for x in b], "a": [list(x) for x in a]}}


def bn_snap(s, L, bids, asks, c=1):
    body = json.dumps({"lastUpdateId": L, "E": 1, "T": 1, "bids": [list(x) for x in bids],
                       "asks": [list(x) for x in asks]})
    return mk("snapshot", c=c, s=s, sw=0, sm=0, body=body)


class BinanceSource(unittest.TestCase):
    """record_l2.BinanceFutures with a fake REST fetch; no request leaves the process."""

    def wait_done(self, src):
        import time
        for _ in range(200):
            if not src.done.empty():
                return
            time.sleep(0.01)
        self.fail("fake snapshot fetch did not complete")

    def test_subscribe_message_lists_every_stream_once(self):
        src = rl.BinanceFutures(["BTCUSDC", "ETHUSDC"], fetch=lambda s: "{}")
        msgs = src.subscribe_msgs()
        self.assertEqual(len(msgs), 1)
        self.assertEqual(msgs[0]["method"], "SUBSCRIBE")
        self.assertEqual(msgs[0]["params"], [
            "btcusdc@depth@100ms", "btcusdc@bookTicker", "ethusdc@depth@100ms", "ethusdc@bookTicker"])
        self.assertEqual(src.expected_acks, 1)
        self.assertEqual(src.url, "wss://fstream.binance.com/public/stream")

    def test_market_route_carries_trades_and_mark_prices(self):
        """The server sample on the legacy /stream route held 0 aggTrade and 0 markPriceUpdate
        in 5.2 minutes; they are requested on /market."""
        src = rl.BinanceFuturesMarket(["BTCUSDC"])
        self.assertEqual(src.url, "wss://fstream.binance.com/market/stream")
        self.assertEqual(src.subscribe_msgs(), [{"method": "SUBSCRIBE", "id": 1,
                                                 "params": ["btcusdc@aggTrade", "btcusdc@markPrice@1s"]}])
        self.assertEqual(src.check({"result": None, "id": 1}, 0), [])
        self.assertEqual(src.acks, 1)

    def test_market_route_aggregate_trade_id_gap(self):
        src = rl.BinanceFuturesMarket(["BTCUSDC"])

        def agg(a):
            return {"stream": "btcusdc@aggTrade", "data": {"e": "aggTrade", "E": 1, "s": "BTCUSDC", "a": a,
                                                           "p": "1.0", "q": "1", "f": a, "l": a, "T": 1, "m": True}}
        self.assertEqual(src.check(agg(5), 0), [])
        self.assertEqual(src.check(agg(6), 0), [])
        self.assertEqual(src.check(agg(9), 0), [("gap", {"kind": "agg_trade_id", "s": "BTCUSDC", "expected": 7, "got": 9})])
        src.on_connect()
        self.assertEqual(src.check(agg(20), 0), [])            # new connection: no gap
        self.assertEqual(lb.exchange_times("bm", agg(1)), [("aggTrade", "BTCUSDC", 10 ** 6)])

    def test_bn_flag_records_both_routes(self):
        import unittest.mock as um
        seen = {}

        def fake_run(coro):
            coro.close()
        with um.patch.object(rl.asyncio, "run", fake_run), \
                um.patch.object(rl, "BinanceFutures", side_effect=lambda s: seen.setdefault("bn", s) and None), \
                um.patch.object(rl, "BinanceFuturesMarket", side_effect=lambda s: seen.setdefault("bm", s) and None):
            try:
                rl.main(["--out", tempfile.mkdtemp()])
            except SystemExit:
                pass
        self.assertEqual(seen, {"bn": ["BTCUSDC"], "bm": ["BTCUSDC"]})

    def test_ack_counts_and_error_reply_is_a_sub_error(self):
        src = rl.BinanceFutures(["BTCUSDC"], fetch=lambda s: "{}")
        self.assertEqual(src.check({"result": None, "id": 1}, 0), [])
        self.assertEqual(src.acks, 1)
        out = src.check({"error": {"code": 2, "msg": "Invalid request"}, "id": 1}, 0)
        self.assertEqual([k for k, _ in out], ["sub_error"])
        self.assertEqual(src.stats["sub_errors"], 1)

    def test_first_diff_requests_a_snapshot_and_marker_carries_the_raw_body(self):
        calls = []
        body = '{"lastUpdateId":10,"E":1,"T":1,"bids":[["1.0","2"]],"asks":[["1.1","3"]]}'
        src = rl.BinanceFutures(["BTCUSDC"], fetch=lambda s: calls.append(s) or body)
        self.assertEqual(src.check(bn_depth("BTCUSDC", 5, 8, 4), 1000), [])
        self.wait_done(src)
        out = src.check(bn_depth("BTCUSDC", 9, 12, 8), 2000)
        self.assertEqual(calls, ["BTCUSDC"])
        self.assertEqual([k for k, _ in out], ["snapshot"])
        f = out[0][1]
        self.assertEqual(f["s"], "BTCUSDC")
        self.assertEqual(f["body"], body)                 # verbatim REST text
        self.assertTrue(f["sw"] > 0 and f["sm"] > 0)

    def test_pu_gap_is_marked_and_requests_a_new_snapshot(self):
        calls = []
        src = rl.BinanceFutures(["BTCUSDC"], fetch=lambda s: calls.append(s) or "{}")
        src.check(bn_depth("BTCUSDC", 5, 8, 4), 1000)
        self.wait_done(src)
        src.check(bn_depth("BTCUSDC", 9, 12, 8), 2000)          # contiguous: drains the snapshot
        out = src.check(bn_depth("BTCUSDC", 20, 25, 19), 3000)  # pu 19 != last u 12
        self.assertIn(("gap", {"kind": "depth_pu", "s": "BTCUSDC", "expected": 12, "got": 19}), out)
        self.wait_done(src)
        self.assertEqual(calls, ["BTCUSDC", "BTCUSDC"])
        self.assertEqual(src.stats["gaps"], 1)

    def test_failed_snapshot_is_retried_after_30_seconds(self):
        def fail(s):
            raise OSError("HTTP 503")
        src = rl.BinanceFutures(["BTCUSDC"], snap_every_s=900.0, fetch=fail)
        w0 = 10 ** 18
        src.check(bn_depth("BTCUSDC", 1, 2, 0), w0)
        self.wait_done(src)
        out = src.check(bn_depth("BTCUSDC", 3, 4, 2), w0 + 1)
        self.assertEqual([k for k, _ in out], ["snapshot_failed"])
        self.assertIn("503", out[0][1]["error"])
        src.check(bn_depth("BTCUSDC", 5, 6, 4), w0 + 29 * 10 ** 9)
        self.assertTrue(src.want.empty() and not src.pending)     # not yet
        src.check(bn_depth("BTCUSDC", 7, 8, 6), w0 + 31 * 10 ** 9)
        self.assertIn("BTCUSDC", src.pending)                     # retried

    def test_periodic_snapshot_every_snap_every_s(self):
        calls = []
        src = rl.BinanceFutures(["BTCUSDC"], snap_every_s=900.0, fetch=lambda s: calls.append(s) or "{}")
        w0 = 10 ** 18
        src.check(bn_depth("BTCUSDC", 1, 2, 0), w0)
        self.wait_done(src)
        src.check(bn_depth("BTCUSDC", 3, 4, 2), w0 + 1)
        src.check(bn_depth("BTCUSDC", 5, 6, 4), w0 + 899 * 10 ** 9)
        self.assertEqual(calls, ["BTCUSDC"])
        src.check(bn_depth("BTCUSDC", 7, 8, 6), w0 + 900 * 10 ** 9)
        self.wait_done(src)
        self.assertEqual(calls, ["BTCUSDC", "BTCUSDC"])

    def test_reconnect_resets_continuity(self):
        src = rl.BinanceFutures(["BTCUSDC"], fetch=lambda s: "{}")
        src.check(bn_depth("BTCUSDC", 1, 2, 0), 1)
        src.on_connect()
        out = src.check(bn_depth("BTCUSDC", 50, 60, 49), 2)       # new connection: no gap
        self.assertFalse([k for k, _ in out if k == "gap"])

    def test_exchange_times_uses_event_time(self):
        msg = bn_depth("BTCUSDC", 1, 2, 0, E=1794538881801)
        self.assertEqual(lb.exchange_times("bn", msg), [("depthUpdate", "BTCUSDC", 1794538881801 * 10 ** 6)])


class BinanceBook(unittest.TestCase):
    def test_real_excerpt_bridges_snapshot_and_matches_book_ticker(self):
        """Real DOGEUSDC messages from the 2026-11-13 server sample (see fixtures/SOURCES.md)."""
        rep = lb.BNReplay(lb.iter_records([BN_EXCERPT]), symbols={"DOGEUSDC"})
        kinds, tickers = [], 0
        for ev in rep:
            kinds.append(ev.kind)
            if ev.kind == "ticker":
                bids, asks = rep.top("DOGEUSDC", 1)
                self.assertEqual((bids[0][0], asks[0][0]), (D(ev.d["b"]), D(ev.d["a"])))
                tickers += 1
        # 7 diffs received before the REST snapshot all end before lastUpdateId: dropped;
        # the first diff after it spans lastUpdateId (U <= L <= u) and bridges.
        self.assertEqual(kinds.count("drop"), 7)
        self.assertEqual(rep.stats["deltas"], 12)
        self.assertEqual(rep.stats["gaps"] + rep.stats["bridge_missing"], 0)
        self.assertEqual(tickers, 7)
        first = kinds.index("delta")
        self.assertEqual(kinds[kinds.index("snapshot") + 1:first], ["drop"] * 7)
        bids, asks = rep.top("DOGEUSDC", 3)
        self.assertTrue(bids[0][0] < asks[0][0])

    def test_buffered_diff_bridges_and_later_pu_must_chain(self):
        S = "BTCUSDC"
        recs = [rec(bn_depth(S, 1, 5, 0, b=[("10.0", "1")])),           # u < L: dropped
                rec(bn_depth(S, 6, 12, 5, b=[("10.0", "4")])),          # U <= 10 <= u: bridge
                bn_snap(S, 10, [("10.0", "3"), ("9.0", "1")], [("11.0", "2")]),
                rec(bn_depth(S, 13, 14, 12, a=[("11.0", "0"), ("12.0", "5")])),
                rec(bn_depth(S, 16, 17, 15, b=[("9.0", "0")]))]         # pu 15 != 14: gap
        rep = lb.BNReplay(recs)
        kinds = [e.kind for e in rep]
        self.assertEqual(kinds, ["snapshot", "drop", "delta", "delta", "gap"])
        self.assertFalse(rep.valid[S])
        self.assertEqual(rep.books[S].top(2), ([(D("10.0"), D("4")), (D("9.0"), D("1"))], [(D("12.0"), D("5"))]))

    def test_missing_bridge_invalidates_and_next_snapshot_recovers(self):
        S = "BTCUSDC"
        recs = [bn_snap(S, 10, [("10.0", "3")], [("11.0", "2")]),
                rec(bn_depth(S, 12, 15, 11, b=[("10.0", "1")])),        # U 12 > L 10: no bridge
                rec(bn_depth(S, 16, 20, 15, b=[("10.0", "2")])),        # buffered while invalid
                bn_snap(S, 18, [("10.0", "7")], [("11.0", "2")]),        # bridges with 16..20
                rec(bn_depth(S, 21, 22, 20, a=[("11.0", "1")]))]
        rep = lb.BNReplay(recs)
        kinds = [e.kind for e in rep]
        self.assertEqual(kinds, ["snapshot", "bridge", "snapshot", "drop", "delta", "delta"])
        self.assertTrue(rep.valid[S])
        self.assertEqual(rep.books[S].top(1), ([(D("10.0"), D("2"))], [(D("11.0"), D("1"))]))

    def test_periodic_snapshot_while_valid_is_a_check(self):
        S = "BTCUSDC"
        recs = [bn_snap(S, 10, [("10.0", "3")], [("11.0", "2")]),
                rec(bn_depth(S, 9, 12, 8, b=[("10.0", "1")])),
                bn_snap(S, 12, [("10.0", "1")], [("11.0", "2")]),
                bn_snap(S, 12, [("10.0", "9")], [("11.0", "2")]),
                bn_snap(S, 30, [("10.0", "9")], [("11.0", "2")])]
        rep = lb.BNReplay(recs)
        checks = [e.d for e in rep if e.kind == "check"]
        self.assertEqual(checks, [(12, True), (12, False), (30, None)])
        self.assertEqual(rep.stats["snapshots"], 1)

    def test_connect_marker_invalidates(self):
        S = "BTCUSDC"
        recs = [bn_snap(S, 10, [("10.0", "3")], [("11.0", "2")]),
                mk("connect", c=2),
                rec(bn_depth(S, 11, 12, 10), c=2)]
        rep = lb.BNReplay(recs)
        list(rep)
        self.assertFalse(rep.valid[S])
        self.assertEqual(len(rep.buffer[S]), 1)

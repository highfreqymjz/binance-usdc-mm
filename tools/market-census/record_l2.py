#!/usr/bin/env python3
"""Tick-by-tick L2 + cross-venue lead recorder (public WebSocket feeds only; no account,
no keys, no orders).

One process records three public sources concurrently:

  kf  Kraken Futures   wss://futures.kraken.com/ws/v1   book (snapshot + deltas), trade, ticker, heartbeat
  cb  Coinbase Exchange wss://ws-feed.exchange.coinbase.com   ticker, matches, heartbeat (unauthenticated)
  ks  Kraken spot      wss://ws.kraken.com/v2           ticker (event_trigger=bbo), trade, book depth 10

  python3 record_l2.py --duration 3m --out ~/Projects/kraken-census/l2/trial
  python3 record_l2.py --duration 120h                     # default --out ~/Projects/kraken-census/l2

Every received message is stored verbatim with local receive times and a connection
number; see README "L2 录制" for the format. Markers (connect, disconnect, gap, resync,
clock_jump, stale, rejected, start, end) are written inline in the same stream.

Exit: Ctrl-C / SIGTERM closes the sockets, flushes and writes an "end" marker per source.
A handshake answered with HTTP 4xx (including 429) stops that source for the rest of the
run (no retry); the other sources continue.
"""
import argparse
import asyncio
import gzip
import json
import os
import queue
import random
import re
import shutil
import signal
import sys
import threading
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

from l2book import KrakenSpotBook, exchange_times  # noqa: E402

UA = "market-census/0.2 (public market data research)"
VERSION = 1

KF_URL = "wss://futures.kraken.com/ws/v1"
CB_URL = "wss://ws-feed.exchange.coinbase.com"
KS_URL = "wss://ws.kraken.com/v2"
KF_INSTRUMENTS = "https://futures.kraken.com/derivatives/api/v3/instruments"

# BTC/ETH/SOL/XRP plus the four most active contracts of the 2026-11-11 census by number of
# "100 trades per poll were all new" overflow flags (PF_ZECUSD, PF_HYPEUSD, PF_NEARUSD) and
# PF_XMRUSD (the contract that carried half of the only positive in-sample rule).
DEFAULT_KF = ["PF_XBTUSD", "PF_ETHUSD", "PF_SOLUSD", "PF_XRPUSD",
              "PF_ZECUSD", "PF_HYPEUSD", "PF_NEARUSD", "PF_XMRUSD"]
DEFAULT_CB = ["BTC-USD", "ETH-USD", "SOL-USD", "XRP-USD"]
DEFAULT_KS = ["BTC/USD", "ETH/USD", "SOL/USD", "XRP/USD"]
# USD-M serves book data on /public and regular market data (aggTrade, markPrice) on /market;
# the legacy /stream route delivered no aggTrade/markPriceUpdate at all in the 2026-11-13
# server sample (5.2 min, 8 symbols, subscription acknowledged).
BN_URL = "wss://fstream.binance.com/public/stream"
BM_URL = "wss://fstream.binance.com/market/stream"
BN_DEPTH = "https://fapi.binance.com/fapi/v1/depth?symbol=%s&limit=1000"
BN_INFO = "https://fapi.binance.com/fapi/v1/exchangeInfo"
DEFAULT_BN = ["BTCUSDC", "ETHUSDC", "SOLUSDC", "XRPUSDC", "BNBUSDC", "DOGEUSDC", "BTCUSDT", "ETHUSDT"]
MAX_KF = 8
# message kinds (l2book.exchange_times) whose exchange timestamp is the event time
LAG_KINDS = frozenset(["book", "trade", "heartbeat", "match", "depthUpdate", "aggTrade"])


def wall_ns():
    return time.time_ns()


def mono_ns():
    return time.monotonic_ns()


def parse_duration(s):
    """'90' -> 90 s, '3m', '2.5h', '1d'; '0' = run until stopped."""
    m = re.fullmatch(r"\s*([0-9]*\.?[0-9]+)\s*([smhd]?)\s*", str(s))
    if not m:
        raise argparse.ArgumentTypeError("bad duration %r (use e.g. 180, 3m, 120h)" % s)
    return float(m.group(1)) * {"": 1, "s": 1, "m": 60, "h": 3600, "d": 86400}[m.group(2)]


# --------------------------------------------------------------------------- writer
class RawWriter(object):
    """Hourly gzip ndjson per source: <out>/<src>/<src>-YYYYMMDD-HH-r<run>.ndjson.gz.

    The UTC hour comes from the local wall receive time. A new process never appends to a
    file of an earlier run (``run`` is in the name), so a file truncated by a crash cannot
    hide data written after it. ``flush`` does a gzip sync flush: everything before it can be
    read back even if the process is killed afterwards.
    """

    def __init__(self, out, src, run_id, compresslevel=6):
        self.dir = os.path.join(out, src)
        os.makedirs(self.dir, exist_ok=True)
        self.src = src
        self.run_id = run_id
        self.level = compresslevel
        self.cur_key = None
        self.fh = None
        self.lines = 0
        self.files = []

    def _open_for(self, w):
        key = time.strftime("%Y%m%d-%H", time.gmtime(w / 1e9))
        if key != self.cur_key:
            self.close()
            p = os.path.join(self.dir, "%s-%s-r%s.ndjson.gz" % (self.src, key, self.run_id))
            self.fh = gzip.open(p, "ab", compresslevel=self.level)
            self.cur_key = key
            self.files.append(p)
        return self.fh

    def write_line(self, w, line):
        self._open_for(w).write(line.encode("utf-8"))
        self.lines += 1

    def flush(self):
        if self.fh is not None:
            self.fh.flush()

    def close(self):
        if self.fh is not None:
            self.fh.close()
            self.fh = None
            self.cur_key = None


def encode_raw(conn, w, m, raw):
    """One stored line for a received message; the payload is embedded byte-for-byte."""
    if isinstance(raw, bytes):
        raw = raw.decode("utf-8", "replace")
    if "\n" in raw or "\r" in raw:
        return '{"c":%d,"w":%d,"m":%d,"rs":%s}\n' % (conn, w, m, json.dumps(raw))
    return '{"c":%d,"w":%d,"m":%d,"r":%s}\n' % (conn, w, m, raw)


def encode_marker(conn, w, m, kind, fields):
    d = {"c": conn, "w": w, "m": m, "mk": kind}
    d.update(fields)
    return json.dumps(d, separators=(",", ":"), default=str) + "\n"


# --------------------------------------------------------------------------- sources
class Source(object):
    """Venue protocol: subscription messages, ack/heartbeat handling and live gap checks.

    ``check(msg)`` returns a list of (marker_kind, fields) to write and may queue resync
    requests in ``self.outbox`` (messages to send on the current connection).
    """
    name = "?"
    url = None
    ping_interval = 20.0     # websocket protocol ping
    app_ping = None          # seconds between application-level pings, if any

    def __init__(self, symbols):
        self.symbols = list(symbols)
        self.outbox = []
        self.expected_acks = 0
        self.acks = 0
        self.stats = {"msgs": 0, "bytes": 0, "gaps": 0, "reconnects": 0, "resyncs": 0,
                      "sub_errors": 0, "unparsed": 0}
        self.lag = [0, 0.0, 0.0]   # receive-delay count, sum, max (s) since the last progress line
        self.lag_strikes = 0
        self.lag_disabled = False

    def subscribe_msgs(self):
        raise NotImplementedError

    def on_connect(self):
        """Reset per-connection state; called before subscribing."""
        self.outbox = []
        self.acks = 0

    def check(self, msg, w, raw=None):
        return []

    def app_ping_msg(self, n):
        return None

    def _gap(self, **f):
        self.stats["gaps"] += 1
        return ("gap", f)


class KrakenFutures(Source):
    """Docs: docs.kraken.com/exchange/api-reference/futures-websocket/{book,trade,ticker,heartbeat}.

    ``seq`` is per product and per feed; on the live feed (probe 2026-11-13) it increased by
    exactly 1 per message for book (snapshot seq S, first delta S+1) and for trade.
    A book seq jump invalidates the book; we unsubscribe/resubscribe that product's book to
    get a fresh snapshot (at most once per ``resync_min_s``).
    """
    name = "kf"
    url = KF_URL

    def __init__(self, symbols, resync_min_s=10.0):
        Source.__init__(self, symbols)
        self.book_seq = {}
        self.trade_seq = {}          # survives reconnects: detects trades lost while down
        self.last_resync = {}
        self.resync_min_s = resync_min_s

    def subscribe_msgs(self):
        msgs = [{"event": "subscribe", "feed": f, "product_ids": self.symbols}
                for f in ("book", "trade", "ticker")]
        msgs.append({"event": "subscribe", "feed": "heartbeat"})
        # one "subscribed" ack per product for product feeds, one for heartbeat
        self.expected_acks = 3 * len(self.symbols) + 1
        return msgs

    def on_connect(self):
        Source.on_connect(self)
        self.book_seq = {}

    def check(self, msg, w, raw=None):
        ev = msg.get("event")
        if ev is not None:
            if ev == "subscribed":
                self.acks += 1
            elif ev in ("subscribed_failed", "error", "alert"):
                self.stats["sub_errors"] += 1
                return [("sub_error", {"msg": msg})]
            return []
        feed = msg.get("feed")
        p = msg.get("product_id")
        out = []
        if feed == "book_snapshot":
            self.book_seq[p] = msg.get("seq")
        elif feed == "book":
            last = self.book_seq.get(p)
            s = msg.get("seq")
            if last is None:
                out.append(self._gap(kind="book_no_snapshot", s=p, got=s))
                self.book_seq[p] = s
                out += self._resync(p, w)
            elif s != last + 1:
                out.append(self._gap(kind="book_seq", s=p, expected=last + 1, got=s))
                self.book_seq[p] = s
                out += self._resync(p, w)
            else:
                self.book_seq[p] = s
        elif feed == "trade_snapshot":
            seqs = [t.get("seq") for t in msg.get("trades", []) if t.get("seq") is not None]
            if seqs:
                last = self.trade_seq.get(p)
                if last is not None and min(seqs) > last + 1:
                    out.append(self._gap(kind="trade_seq_reconnect", s=p, expected=last + 1,
                                         got=min(seqs)))
                self.trade_seq[p] = max(max(seqs), last or 0)
        elif feed == "trade":
            s = msg.get("seq")
            last = self.trade_seq.get(p)
            if s is not None:
                if last is not None and s > last + 1:
                    out.append(self._gap(kind="trade_seq", s=p, expected=last + 1, got=s))
                if last is None or s > last:
                    self.trade_seq[p] = s
        return out

    def _resync(self, p, w):
        last = self.last_resync.get(p)
        if last is not None and (w - last) / 1e9 < self.resync_min_s:
            return []
        self.last_resync[p] = w
        self.stats["resyncs"] += 1
        self.outbox.append({"event": "unsubscribe", "feed": "book", "product_ids": [p]})
        self.outbox.append({"event": "subscribe", "feed": "book", "product_ids": [p]})
        return [("resync", {"s": p, "feed": "book"})]


class Coinbase(Source):
    """Docs: docs.cdp.coinbase.com/exchange/websocket-feed/{overview,channels}.

    Unauthenticated channels only (ticker, matches, heartbeat). ``sequence`` is shared by
    all of a product's order events, so it is not contiguous on ticker/matches; continuity
    is checked with ``trade_id`` on matches (contiguous per product) and with the heartbeat's
    ``last_trade_id``. The docs warn that matches messages can be dropped.
    Note: on ``match`` the ``side`` field is the MAKER side (docs); taker = opposite.
    """
    name = "cb"
    url = CB_URL

    def __init__(self, symbols):
        Source.__init__(self, symbols)
        self.last_tid = {}           # survives reconnects
        self.hb_pending = {}         # product -> heartbeat last_trade_id not yet seen in matches
        self.last_seq = {}

    def subscribe_msgs(self):
        self.expected_acks = 1
        return [{"type": "subscribe", "product_ids": self.symbols,
                 "channels": ["ticker", "matches", "heartbeat"]}]

    def on_connect(self):
        Source.on_connect(self)
        self.hb_pending = {}
        self.last_seq = {}

    def check(self, msg, w, raw=None):
        t = msg.get("type")
        p = msg.get("product_id")
        out = []
        if t == "subscriptions":
            self.acks += 1
        elif t == "error":
            self.stats["sub_errors"] += 1
            out.append(("sub_error", {"msg": msg}))
        elif t in ("match", "last_match"):
            tid = msg.get("trade_id")
            last = self.last_tid.get(p)
            if tid is not None:
                if last is not None and tid > last + 1:
                    kind = "trade_id_reconnect" if t == "last_match" else "trade_id"
                    out.append(self._gap(kind=kind, s=p, expected=last + 1, got=tid))
                if last is None or tid > last:
                    self.last_tid[p] = tid
        elif t == "heartbeat":
            lt = msg.get("last_trade_id")
            prev = self.hb_pending.pop(p, None)
            have = self.last_tid.get(p)
            if prev is not None and have is not None and have < prev:
                out.append(self._gap(kind="heartbeat_trade_missing", s=p, expected=prev, have=have))
                self.last_tid[p] = prev
            if lt is not None and (have is None or lt > have):
                self.hb_pending[p] = lt   # give matches one heartbeat interval to catch up
        if t in ("ticker", "heartbeat") and msg.get("sequence") is not None:
            s = msg["sequence"]
            ls = self.last_seq.get(p)
            if ls is not None and s < ls:
                out.append(("out_of_order", {"s": p, "type": t, "seq": s, "prev": ls}))
            self.last_seq[p] = max(s, ls or s)
        return out


class KrakenSpot(Source):
    """Docs: docs.kraken.com/exchange/api-reference/spot-websocket-v2/{ticker,trade,book,
    heartbeat,ping,status} and guides/websockets/book-checksum-v2.

    trade_id is a per-book sequence (contiguous); the book carries a CRC32 of the top 10
    levels, verified here on every update from the verbatim text (Decimal parse). A
    checksum mismatch resubscribes that symbol's book. The server closes connections after
    about a minute of inactivity, so an application ping is sent every 30 s.
    """
    name = "ks"
    url = KS_URL
    app_ping = 30.0

    def __init__(self, symbols, book=True, depth=10, resync_min_s=10.0):
        Source.__init__(self, symbols)
        self.book = book
        self.depth = depth
        self.last_tid = {}
        self.books = {}
        self.last_resync = {}
        self.resync_min_s = resync_min_s

    def subscribe_msgs(self):
        msgs = [{"method": "subscribe", "params": {"channel": "ticker", "symbol": self.symbols,
                                                   "event_trigger": "bbo"}},
                {"method": "subscribe", "params": {"channel": "trade", "symbol": self.symbols,
                                                   "snapshot": True}}]
        if self.book:
            msgs.append({"method": "subscribe", "params": {"channel": "book", "symbol": self.symbols,
                                                           "depth": self.depth}})
        self.expected_acks = len(msgs) * len(self.symbols)   # one ack per symbol
        return msgs

    def on_connect(self):
        Source.on_connect(self)
        self.books = {}

    def app_ping_msg(self, n):
        return {"method": "ping", "req_id": n}

    def check(self, msg, w, raw=None):
        out = []
        if "method" in msg:
            if msg.get("method") in ("subscribe",):
                if msg.get("success"):
                    self.acks += 1
                else:
                    self.stats["sub_errors"] += 1
                    out.append(("sub_error", {"msg": msg}))
            return out
        ch = msg.get("channel")
        if ch == "trade":
            by_sym = {}
            for t in msg.get("data", []):
                if t.get("trade_id") is not None:
                    by_sym.setdefault(t.get("symbol"), []).append(t["trade_id"])
            for s, ids in by_sym.items():
                last = self.last_tid.get(s)
                if msg.get("type") == "snapshot":
                    # the snapshot holds the latest 50 trades; a hole only if it starts past last+1
                    ids = sorted(ids)
                    if last is not None and ids[0] > last + 1:
                        out.append(self._gap(kind="trade_id_reconnect", s=s, expected=last + 1, got=ids[0]))
                    self.last_tid[s] = max(ids[-1], last if last is not None else ids[-1])
                    continue
                for tid in ids:
                    if last is not None and tid > last + 1:
                        out.append(self._gap(kind="trade_id", s=s, expected=last + 1, got=tid))
                    if last is None or tid > last:
                        last = tid
                self.last_tid[s] = last
        elif ch == "book" and raw is not None:
            typ = msg.get("type")
            dmsg = json.loads(raw, parse_float=_decimal)
            for d in dmsg.get("data", []):
                s = d.get("symbol")
                if typ == "snapshot":
                    b = KrakenSpotBook(self.depth)
                    b.apply(d, snapshot=True)
                    self.books[s] = b
                else:
                    b = self.books.get(s)
                    if b is None:
                        continue
                    b.apply(d)
                if d.get("checksum") is not None and b.checksum() != d["checksum"]:
                    out.append(self._gap(kind="book_checksum", s=s, got=d["checksum"],
                                         computed=b.checksum()))
                    self.books.pop(s, None)
                    out += self._resync(s, w)
        return out

    def _resync(self, s, w):
        last = self.last_resync.get(s)
        if last is not None and (w - last) / 1e9 < self.resync_min_s:
            return []
        self.last_resync[s] = w
        self.stats["resyncs"] += 1
        self.outbox.append({"method": "unsubscribe", "params": {"channel": "book", "symbol": [s],
                                                                "depth": self.depth}})
        self.outbox.append({"method": "subscribe", "params": {"channel": "book", "symbol": [s],
                                                              "depth": self.depth}})
        return [("resync", {"s": s, "feed": "book"})]


class BinanceFutures(Source):
    """USD-M futures public market streams (developers.binance.com, derivatives, USD-M,
    websocket market streams). Off by default; public data only, no key.

    Route /public, streams per symbol: diff depth @100ms and bookTicker (aggTrade and
    markPrice live on /market, see BinanceFuturesMarket). Depth
    continuity: each event's ``pu`` must equal the previous event's ``u``. REST depth
    snapshots (limit 1000) are fetched by a helper thread after the first diff of a
    connection, after a gap, and every ``snap_every_s``; they are stored as ``snapshot``
    markers carrying the fetch receive times (``sw``/``sm``) and the raw body, so the book
    can be rebuilt offline with the documented U <= lastUpdateId <= u bridge.
    """
    name = "bn"
    url = BN_URL
    ping_interval = None     # the server pings every 3 minutes; the client library pongs

    def __init__(self, symbols, snap_every_s=900.0, fetch=None):
        Source.__init__(self, symbols)
        self.last_u = {}
        self.snap_every_s = snap_every_s
        self.snap_at = {}
        self.fetch = fetch or self._fetch
        self.want = queue.Queue()
        self.done = queue.Queue()
        self.pending = set()
        self.thread = None

    def subscribe_msgs(self):
        self.expected_acks = 1
        params = []
        for sym in self.symbols:
            l = sym.lower()
            params += [l + "@depth@100ms", l + "@bookTicker"]
        return [{"method": "SUBSCRIBE", "params": params, "id": 1}]

    def on_connect(self):
        Source.on_connect(self)
        self.last_u = {}
        self.snap_at = {}

    @staticmethod
    def _fetch(sym):
        req = urllib.request.Request(BN_DEPTH % sym, headers={"User-Agent": UA})
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.read().decode("utf-8")

    def _worker(self):
        while True:
            sym = self.want.get()
            try:
                body = self.fetch(sym)
                self.done.put((sym, wall_ns(), mono_ns(), body, None))
            except Exception as e:  # noqa: BLE001
                self.done.put((sym, wall_ns(), mono_ns(), None, repr(e)[:200]))
            time.sleep(0.25)

    def _request(self, sym, w):
        if sym in self.pending:
            return
        if self.thread is None:
            self.thread = threading.Thread(target=self._worker, daemon=True)
            self.thread.start()
        self.pending.add(sym)
        self.snap_at[sym] = w
        self.want.put(sym)

    def check(self, msg, w, raw=None):
        out = []
        if "id" in msg and "stream" not in msg:
            if msg.get("result", 0) is None:
                self.acks += 1
            else:
                self.stats["sub_errors"] += 1
                out.append(("sub_error", {"msg": msg}))
        d = msg.get("data")
        if isinstance(d, dict) and d.get("e") == "depthUpdate":
            sym = d.get("s")
            last = self.last_u.get(sym)
            pu, u = d.get("pu"), d.get("u")
            gap = last is not None and pu is not None and pu != last
            if gap:
                out.append(self._gap(kind="depth_pu", s=sym, expected=last, got=pu))
            self.last_u[sym] = u
            at = self.snap_at.get(sym)
            if gap or at is None or (w - at) / 1e9 >= self.snap_every_s:
                self._request(sym, w)
        while True:
            try:
                sym, sw, sm, body, err = self.done.get_nowait()
            except queue.Empty:
                break
            self.pending.discard(sym)
            if err is not None:
                self.snap_at[sym] = w - int((self.snap_every_s - 30.0) * 1e9)   # retry in 30 s
                out.append(("snapshot_failed", {"s": sym, "error": err}))
            else:
                self.stats["resyncs"] += 1
                out.append(("snapshot", {"s": sym, "sw": sw, "sm": sm, "body": body}))
        return out


class BinanceFuturesMarket(Source):
    """USD-M route /market: aggTrade and markPrice@1s per symbol (no book, no snapshot).

    Aggregate trade ids ``a`` rise by exactly 1 per symbol on one connection; a jump is
    written as a ``gap`` (kind ``agg_trade_id``). Mark price updates carry no sequence.
    """
    name = "bm"
    url = BM_URL
    ping_interval = None     # the server pings; the client library pongs

    def __init__(self, symbols):
        Source.__init__(self, symbols)
        self.last_a = {}

    def subscribe_msgs(self):
        self.expected_acks = 1
        params = []
        for sym in self.symbols:
            l = sym.lower()
            params += [l + "@aggTrade", l + "@markPrice@1s"]
        return [{"method": "SUBSCRIBE", "params": params, "id": 1}]

    def on_connect(self):
        Source.on_connect(self)
        self.last_a = {}

    def check(self, msg, w, raw=None):
        out = []
        if "id" in msg and "stream" not in msg:
            if msg.get("result", 0) is None:
                self.acks += 1
            else:
                self.stats["sub_errors"] += 1
                out.append(("sub_error", {"msg": msg}))
        d = msg.get("data")
        if isinstance(d, dict) and d.get("e") == "aggTrade":
            sym, a = d.get("s"), d.get("a")
            last = self.last_a.get(sym)
            if last is not None and a is not None and a != last + 1:
                out.append(self._gap(kind="agg_trade_id", s=sym, expected=last + 1, got=a))
            if a is not None and (last is None or a > last):
                self.last_a[sym] = a
        return out


def _decimal(s):
    import decimal
    return decimal.Decimal(s)


# --------------------------------------------------------------------------- transport
class Rejected(Exception):
    """Handshake answered with HTTP 4xx: do not retry."""

    def __init__(self, status, detail=""):
        Exception.__init__(self, "HTTP %s %s" % (status, detail))
        self.status = status


async def websockets_connect(url, ping_interval):
    """Default transport: websockets 13.x legacy client. Returns an object with
    ``send(str)``, ``recv() -> str`` and ``close()`` coroutines."""
    import websockets
    try:
        return await websockets.connect(url, user_agent_header=UA, ping_interval=ping_interval,
                                        ping_timeout=20, max_size=64 * 2 ** 20, max_queue=4096,
                                        open_timeout=15, close_timeout=5)
    except websockets.exceptions.InvalidStatusCode as e:
        if 400 <= e.status_code < 500:
            raise Rejected(e.status_code)
        raise


class Backoff(object):
    """Exponential reconnect delay: base * 2^n with +-20 % jitter, capped; reset after a
    connection stayed up for ``stable_s``. Kraken's Cloudflare front bans an IP for 10 min
    after ~150 connection attempts per 10 min (docs), far above what this produces."""

    def __init__(self, base=1.0, cap=60.0, stable_s=60.0, rng=random.random):
        self.base, self.cap, self.stable_s, self.rng = base, cap, stable_s, rng
        self.n = 0

    def next(self):
        d = min(self.cap, self.base * (2 ** self.n))
        self.n += 1
        return d * (0.8 + 0.4 * self.rng())

    def connected_for(self, seconds):
        if seconds >= self.stable_s:
            self.n = 0


# --------------------------------------------------------------------------- recorder
class Recorder(object):
    def __init__(self, sources, out, duration_s=0.0, connect=websockets_connect,
                 wall=wall_ns, mono=mono_ns, run_id=None, stale_s=30.0, ack_timeout_s=15.0,
                 jump_s=2.0, tick_s=1.0, log=None, min_free_gb=1.0, backoff_factory=Backoff,
                 sleep=asyncio.sleep, writers=None, lag_s=5.0, lag_hold_s=10.0, stall_s=3.0):
        self.sources = sources
        self.out = out
        self.duration_s = duration_s
        self.connect = connect
        self.wall = wall
        self.mono = mono
        self.run_id = run_id or "%d" % (wall() // 10 ** 9)
        self.stale_s = stale_s
        self.ack_timeout_s = ack_timeout_s
        self.jump_s = jump_s
        self.tick_s = tick_s
        self.min_free_gb = min_free_gb
        self.log = log or (lambda s: print(time.strftime("%Y-%m-%d %H:%M:%S ") + s, flush=True))
        self.backoff_factory = backoff_factory
        self.sleep = sleep
        self.lag_s = lag_s               # receive delay (wall - exchange time) that counts as lagging
        self.lag_hold_s = lag_hold_s     # ... for this long -> reconnect
        self.stall_s = stall_s           # watchdog tick later than this -> "stall" marker
        self.writers = writers or dict((s.name, RawWriter(out, s.name, self.run_id)) for s in sources)
        self.conn_no = dict((s.name, 0) for s in sources)
        self.live = {}                   # name -> transport of the current connection
        self.kick = {}                   # name -> asyncio.Event (force reconnect); made in run()
        self.stop_ev = None              # made in run(): on Python 3.9 an Event binds to the loop
        self._stop_early = None
        self.rejected = {}
        self.crashed = {}
        self.end_reason = "duration"

    # -- writing
    def mark(self, src, _mk, **fields):
        # marker fields may themselves contain "kind" (gap markers), hence the odd name
        w, m = self.wall(), self.mono()
        self.writers[src.name].write_line(w, encode_marker(self.conn_no[src.name], w, m, _mk, fields))

    def stop(self, reason="signal"):
        if self.stop_ev is None:
            self._stop_early = reason
            return
        if not self.stop_ev.is_set():
            self.end_reason = reason
            self.stop_ev.set()

    # -- per-source connection loop
    async def run_source(self, src):
        bo = self.backoff_factory()
        first = True
        while not self.stop_ev.is_set():
            if not first:
                src.stats["reconnects"] += 1
            first = False
            self.conn_no[src.name] += 1
            self.mark(src, "connect", url=src.url, attempt=bo.n)
            t_up = self.mono()
            reason = None
            try:
                ws = await self.connect(src.url, src.ping_interval)
            except Rejected as e:
                self.mark(src, "rejected", status=e.status)
                self.log("[%s] handshake rejected (HTTP %s): source stopped, no retry" % (src.name, e.status))
                self.rejected[src.name] = e.status
                return
            except Exception as e:  # network / 5xx / timeout
                reason = "connect_failed: %s" % (repr(e)[:200],)
                ws = None
            if ws is not None:
                self.live[src.name] = ws
                try:
                    reason = await self.session(src, ws)
                except Exception as e:
                    reason = "error: %s" % (repr(e)[:200],)
                finally:
                    self.live.pop(src.name, None)
                    try:
                        await ws.close()
                    except Exception:
                        pass
            up_s = (self.mono() - t_up) / 1e9
            bo.connected_for(up_s)
            self.mark(src, "disconnect", reason=reason, up_s=round(up_s, 3))
            if self.stop_ev.is_set():
                break
            if src.name in self.rejected:
                return
            d = bo.next()
            self.log("[%s] disconnected (%s) after %.1fs; reconnect in %.1fs" % (src.name, reason, up_s, d))
            self.mark(src, "reconnect_wait", delay_s=round(d, 3))
            await self._wait(d)

    async def _wait(self, seconds):
        try:
            await asyncio.wait_for(self.stop_ev.wait(), timeout=seconds)
        except asyncio.TimeoutError:
            pass

    async def session(self, src, ws):
        """Subscribe and read until error/stale/kick/stop. Returns the disconnect reason."""
        src.on_connect()
        name = src.name
        self.kick[name].clear()
        subs = src.subscribe_msgs()
        for m in subs:
            await ws.send(json.dumps(m))
        self.mark(src, "subscribe_sent", n=len(subs), expected_acks=src.expected_acks)
        t0 = self.mono()
        last_rx = t0
        last_ping = t0
        acked = False
        ping_n = 0
        lag_since = None
        saw_fresh = False
        writer = self.writers[name]
        conn = self.conn_no[name]
        while True:
            if self.stop_ev.is_set():
                return "stop"
            if self.kick[name].is_set():
                return "kick: " + getattr(self, "_kick_reason", "")
            now = self.mono()
            if src.app_ping and (now - last_ping) / 1e9 >= src.app_ping:
                ping_n += 1
                last_ping = now
                await ws.send(json.dumps(src.app_ping_msg(ping_n)))
            try:
                raw = await asyncio.wait_for(ws.recv(), timeout=self.tick_s)
            except asyncio.TimeoutError:
                now = self.mono()
                if (now - last_rx) / 1e9 > self.stale_s:
                    self.mark(src, "stale", silent_s=round((now - last_rx) / 1e9, 3))
                    return "stale"
                if not acked and (now - t0) / 1e9 > self.ack_timeout_s:
                    self.mark(src, "ack_timeout", acks=src.acks, expected=src.expected_acks)
                    return "ack_timeout"
                continue
            w, m = self.wall(), self.mono()
            last_rx = m
            if isinstance(raw, bytes):
                raw = raw.decode("utf-8", "replace")
            writer.write_line(w, encode_raw(conn, w, m, raw))
            src.stats["msgs"] += 1
            src.stats["bytes"] += len(raw)
            try:
                msg = json.loads(raw)
            except ValueError:
                src.stats["unparsed"] += 1
                continue
            if not isinstance(msg, dict):
                continue
            for kind, f in src.check(msg, w, raw):
                self.mark(src, kind, **f)
            # Receive delay. A connection whose messages arrive ever later (seen live: Kraken
            # Futures drifting to 30 s behind until the keepalive ping timed out) is useless
            # for lead-lag work; reconnect once it has been behind lag_s for lag_hold_s.
            # Tickers are excluded: their timestamps can be the last trade's time (seen up to
            # ~1 s old on liquid products, older on quiet ones).
            lag = None
            for k, _, ex in exchange_times(name, msg):
                if k in LAG_KINDS:
                    lag = (w - ex) / 1e9
            if lag is not None and not src.lag_disabled:
                ls = src.lag
                ls[0] += 1
                ls[1] += lag
                ls[2] = max(ls[2], lag)
                if lag > self.lag_s:
                    if lag_since is None:
                        lag_since = m
                    elif (m - lag_since) / 1e9 > self.lag_hold_s:
                        self.mark(src, "lag", lag_s=round(lag, 3), behind_for_s=round((m - lag_since) / 1e9, 3))
                        # behind from the first message on, several connections in a row: more
                        # likely this machine's clock is off than the feed -> stop checking
                        src.lag_strikes = 0 if saw_fresh else src.lag_strikes + 1
                        if src.lag_strikes >= 3:
                            src.lag_disabled = True
                            self.mark(src, "lag_check_disabled", reason="3 connections lagging from the start; check the clock")
                        return "lag"
                else:
                    lag_since = None
                    saw_fresh = True
            if not acked and src.acks >= src.expected_acks:
                acked = True
                self.mark(src, "subscribed", acks=src.acks, after_s=round((m - t0) / 1e9, 3))
            while src.outbox:
                await ws.send(json.dumps(src.outbox.pop(0)))

    def _task_done(self, src, task):
        if task.cancelled() or task.exception() is None:
            return
        e = task.exception()
        self.crashed[src.name] = repr(e)[:200]
        self.log("[%s] recorder task crashed: %r; source stopped" % (src.name, e))
        try:
            self.mark(src, "crashed", error=repr(e)[:200])
        except Exception:
            pass

    def kick_all(self, reason):
        self._kick_reason = reason
        for ev in self.kick.values():
            ev.set()

    # -- watchdog: flush, clock jumps (sleep/wake), disk, duration, progress
    async def watchdog(self, t_end_mono, progress_s=60.0):
        lw, lm = self.wall(), self.mono()
        last_prog = lm
        last_counts = dict((s.name, 0) for s in self.sources)
        while not self.stop_ev.is_set():
            await self._wait(self.tick_s)
            w, m = self.wall(), self.mono()
            dw, dm = (w - lw) / 1e9, (m - lm) / 1e9
            lw, lm = w, m
            # macOS: the monotonic clock stops while the machine sleeps, the wall clock does
            # not -> dw - dm ~ sleep length. A loop stalled for > stale_s is treated the same.
            if abs(dw - dm) > self.jump_s or dm > max(self.stale_s, 5 * self.tick_s):
                for s in self.sources:
                    self.mark(s, "clock_jump", d_wall_s=round(dw, 3), d_mono_s=round(dm, 3))
                self.log("clock jump: wall %+.1fs mono %+.1fs (sleep/wake?) -> reconnect all" % (dw, dm))
                self.kick_all("clock_jump")
            elif dm > max(self.stall_s, 3 * self.tick_s):
                # The process was not scheduled (SIGSTOP, swap, a long GC, VM pause) while
                # both clocks ran on. TCP buffered the feed, so sequences stay intact and no
                # reconnect is needed, but receive times in this window are late by up to
                # d_mono_s; mark it so lead-lag analysis can exclude it.
                for s in self.sources:
                    self.mark(s, "stall", d_wall_s=round(dw, 3), d_mono_s=round(dm, 3))
                self.log("event loop stalled %.1fs (process paused?); receive times late" % dm)
            for wr in self.writers.values():
                wr.flush()
            if t_end_mono is not None and m >= t_end_mono:
                self.stop("duration")
                break
            if (m - last_prog) / 1e9 >= progress_s:
                el = (m - last_prog) / 1e9
                parts = []
                for s in self.sources:
                    n = s.stats["msgs"]
                    lg = s.lag
                    parts.append("%s %.1f/s gaps=%d rc=%d delay mean %.2fs max %.2fs" % (
                        s.name, (n - last_counts[s.name]) / el, s.stats["gaps"], s.stats["reconnects"],
                        lg[1] / lg[0] if lg[0] else float("nan"), lg[2]))
                    s.lag = [0, 0.0, 0.0]
                    last_counts[s.name] = n
                self.log("progress: " + " | ".join(parts))
                last_prog = m
                try:
                    if shutil.disk_usage(self.out).free < self.min_free_gb * 2 ** 30:
                        self.log("free disk below --min-free-gb; stopping")
                        self.stop("disk")
                except OSError:
                    pass
            if len(self.rejected) == len(self.sources):
                self.stop("all_rejected")

    async def run(self):
        self.stop_ev = asyncio.Event()
        self.kick = dict((s.name, asyncio.Event()) for s in self.sources)
        if self._stop_early:
            self.stop(self._stop_early)
        for s in self.sources:
            self.mark(s, "start", version=VERSION, run=self.run_id, symbols=s.symbols, url=s.url,
                      ua=UA, pid=os.getpid(), duration_s=self.duration_s)
        t_end = self.mono() + int(self.duration_s * 1e9) if self.duration_s > 0 else None
        tasks = [asyncio.ensure_future(self.run_source(s)) for s in self.sources]
        for s, t in zip(self.sources, tasks):
            t.add_done_callback(lambda t, s=s: self._task_done(s, t))
        wd = asyncio.ensure_future(self.watchdog(t_end))
        stopper = asyncio.ensure_future(self.stop_ev.wait())
        await asyncio.wait(tasks + [stopper], return_when=asyncio.FIRST_COMPLETED)
        if all(t.done() for t in tasks):   # every source stopped on its own (all rejected)
            self.stop("all_rejected" if self.rejected else "sources_ended")
        await stopper
        await asyncio.gather(*tasks, return_exceptions=True)
        wd.cancel()
        try:
            await wd
        except (asyncio.CancelledError, Exception):
            pass
        for s in self.sources:
            try:
                self.mark(s, "end", reason=self.end_reason, stats=s.stats)
            except Exception as e:   # e.g. disk full: still close the other files
                self.log("[%s] could not write the end marker: %r" % (s.name, e))
            try:
                self.writers[s.name].close()
            except Exception as e:
                self.log("[%s] close failed: %r" % (s.name, e))
        return self.end_reason


def fetch_instruments(out, run_id, log):
    """Save Kraken Futures instrument metadata (tick size, contract size) once per run."""
    try:
        req = urllib.request.Request(KF_INSTRUMENTS, headers={"User-Agent": UA, "Accept": "application/json"})
        with urllib.request.urlopen(req, timeout=15) as r:
            body = r.read()
        d = os.path.join(out, "meta")
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, "kf-instruments-r%s.json" % run_id), "wb") as f:
            f.write(body)
        return json.loads(body.decode("utf-8"))
    except Exception as e:  # metadata is optional; a 4xx here is logged and not retried
        log("instruments fetch failed (%s); continuing without metadata" % (repr(e)[:200],))
        return None


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", default=os.path.expanduser("~/Projects/kraken-census/l2"))
    ap.add_argument("--duration", type=parse_duration, default=parse_duration("0"),
                    help="e.g. 180, 3m, 120h; 0 = until Ctrl-C/SIGTERM (default)")
    ap.add_argument("--kf", default=",".join(DEFAULT_KF), help="Kraken Futures products (max %d)" % MAX_KF)
    ap.add_argument("--cb", default=",".join(DEFAULT_CB), help="Coinbase products ('' to disable)")
    ap.add_argument("--ks", default=",".join(DEFAULT_KS), help="Kraken spot pairs ('' to disable)")
    ap.add_argument("--bn", default="", help="Binance USD-M futures symbols ('default' = %s); off unless given; records bn (/public) and bm (/market)" % ",".join(DEFAULT_BN))
    ap.add_argument("--no-ks-book", action="store_true", help="do not record the Kraken spot book")
    ap.add_argument("--stale", type=float, default=30.0, help="reconnect after this many silent seconds")
    ap.add_argument("--min-free-gb", type=float, default=2.0)
    ap.add_argument("--no-instruments", action="store_true", help="skip the instruments REST call")
    a = ap.parse_args(argv)

    def lst(s):
        return [x.strip() for x in s.split(",") if x.strip()]
    kf, cb, ks = lst(a.kf), lst(a.cb), lst(a.ks)
    if len(kf) > MAX_KF:
        ap.error("at most %d Kraken Futures products" % MAX_KF)
    srcs = []
    if kf:
        srcs.append(KrakenFutures(kf))
    if cb:
        srcs.append(Coinbase(cb))
    if ks:
        srcs.append(KrakenSpot(ks, book=not a.no_ks_book))
    bn = DEFAULT_BN if a.bn.strip() == "default" else lst(a.bn)
    if bn:
        srcs.append(BinanceFutures(bn))
        srcs.append(BinanceFuturesMarket(bn))
    if not srcs:
        ap.error("nothing to record")
    os.makedirs(a.out, exist_ok=True)
    rec_log = lambda s: print(time.strftime("%Y-%m-%d %H:%M:%S ") + s, flush=True)  # noqa: E731

    async def go():
        rec = Recorder(srcs, a.out, duration_s=a.duration, stale_s=a.stale, log=rec_log,
                       min_free_gb=a.min_free_gb)
        if kf and not a.no_instruments:
            await asyncio.get_event_loop().run_in_executor(None, fetch_instruments, a.out, rec.run_id, rec_log)
        loop = asyncio.get_event_loop()
        for sig in (signal.SIGINT, signal.SIGTERM):
            try:
                loop.add_signal_handler(sig, rec.stop, "signal %d" % sig)
            except (NotImplementedError, RuntimeError):
                pass
        rec_log("recording run %s -> %s : %s (duration %s)" % (
            rec.run_id, a.out, "; ".join("%s=%s" % (s.name, ",".join(s.symbols)) for s in srcs),
            ("%.0fs" % a.duration) if a.duration else "until stopped"))
        reason = await rec.run()
        for s in srcs:
            rec_log("[%s] end: %s" % (s.name, json.dumps(s.stats)))
        rec_log("done (%s)" % reason)
        return 4 if rec.rejected else (5 if rec.crashed else 0)

    return asyncio.run(go())


if __name__ == "__main__":
    sys.exit(main())

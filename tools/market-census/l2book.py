#!/usr/bin/env python3
"""Read record_l2.py output and rebuild books; conservative queue-position estimate.

  python3 l2book.py report ~/Projects/kraken-census/l2/trial      # trial statistics (Markdown)

Library use:

  from l2book import iter_records, KFReplay, QueueEstimate, estimate_queue
  rep = KFReplay(iter_records(root, "kf"), symbols={"PF_XBTUSD"})
  for ev in rep:                       # time order of the recorded stream
      if ev.kind == "delta" and rep.valid[ev.s]:
          bids, asks = rep.books[ev.s].top(5)
      elif ev.kind == "trade":
          ...

Kraken Futures book rebuild (docs: futures-websocket/book): ``book_snapshot`` holds the full
book; each ``book`` message sets the ABSOLUTE quantity of one level (qty 0 removes it).
``seq`` must rise by exactly 1 per product; after a jump, a reconnect or a resync the book
is marked invalid and deltas are ignored until the next snapshot.

Queue estimate assumptions (QueueEstimate) -- deliberately unfavourable to us:
  * Our order is hypothetical: it is not in the feed and does not change anyone's behaviour.
  * At placement, everything visible at our price is ahead of us (we join the back).
  * The quantity ahead of us shrinks only through (a) trades at our price on our side, and
    (b) cancellations that cannot have come from behind us. A level decrease that is not
    explained by a trade (within ``match_ms``) is a cancellation; it is charged to the
    queue BEHIND us first and only the part exceeding the volume behind us reduces the
    quantity ahead. (We cannot tell who cancelled; this is the worst case for us.)
  * Increases join behind us.
  * Only trades executed after we joined count (exchange time > placement time), and only
    book trades (type fill/liquidation; block and termination trades are ignored).
  * We are filled only by trade evidence: a trade at our price beyond the quantity ahead
    fills us (up to our size); a trade at a price through ours (e.g. a sell below our bid)
    fills us completely. A book that merely crosses our price without a trade does not.
  * Trades and book deltas come from different feeds; a trade and the level decrease it
    causes are matched FIFO by quantity if they ARRIVE within ``match_ms`` of each other
    (local receive time, default 2000 ms). Measured on the trial (README): the book delta
    usually arrives first and the trade message up to ~0.75 s later, while their exchange
    timestamps agree to a few ms. An exchange-time window would expire the decrease before
    the trade arrives and count the same quantity twice (in our favour).
    Within that window the volume behind us may be under-stated (see README).
"""
import bisect
import collections
import decimal
import glob
import gzip
import json
import os
import re
import sys
import zlib

FNAME = re.compile(r"^(?P<src>[a-z]+)-(?P<hour>\d{8}-\d{2})-r(?P<run>\d+)\.ndjson\.gz$")


# --------------------------------------------------------------------------- files
def list_files(root, src, run=None):
    d = os.path.join(root, src)
    out = []
    for p in glob.glob(os.path.join(d, "%s-*.ndjson.gz" % src)):
        m = FNAME.match(os.path.basename(p))
        if m and (run is None or m.group("run") == str(run)):
            out.append(((m.group("hour"), int(m.group("run"))), p))
    out.sort()
    return [p for _, p in out]


def iter_lines(path):
    """Raw text lines of one file; a truncated tail (crash) ends the file quietly."""
    try:
        with gzip.open(path, "rt", encoding="utf-8") as f:
            for line in f:
                if line.endswith("\n"):
                    yield line
    except (EOFError, OSError, zlib.error):
        return


def iter_records(root_or_files, src=None, parse_float=None):
    """Yield stored records in file order. Data records: {"c","w","m","r": message}
    (or "rs": raw string when the message was not one line); markers: {"c","w","m","mk",...}.
    Records from runs started in the same hour are read run by run, so within an hour they
    are not merged by time; across hours the order is chronological."""
    files = list_files(root_or_files, src) if src is not None else list(root_or_files)
    for p in files:
        for line in iter_lines(p):
            try:
                rec = json.loads(line, parse_float=parse_float) if parse_float else json.loads(line)
            except ValueError:
                continue
            if "rs" in rec:
                try:
                    rec["r"] = json.loads(rec["rs"], parse_float=parse_float) if parse_float else json.loads(rec["rs"])
                except ValueError:
                    pass
            yield rec


# --------------------------------------------------------------------------- Kraken spot book
def _ck_fmt(d):
    s = format(d, "f") if isinstance(d, decimal.Decimal) else str(d)
    return s.replace(".", "").lstrip("0")


class KrakenSpotBook(object):
    """Kraken spot v2 book (docs: spot-websocket-v2/book, guides/websockets/book-checksum-v2).

    Prices/quantities must be Decimals parsed from the verbatim text, otherwise trailing zeros
    are lost and the CRC32 cannot match."""

    def __init__(self, depth=10):
        self.depth = depth
        self.bids = {}
        self.asks = {}

    def apply(self, d, snapshot=False):
        if snapshot:
            self.bids, self.asks = {}, {}
        for side, book in (("bids", self.bids), ("asks", self.asks)):
            for lv in d.get(side, []):
                p, q = lv["price"], lv["qty"]
                if q == 0:
                    book.pop(p, None)
                else:
                    book[p] = q
        # levels that fall out of the subscribed depth are not deleted by the feed
        if len(self.bids) > self.depth:
            for p in sorted(self.bids)[:-self.depth]:
                del self.bids[p]
        if len(self.asks) > self.depth:
            for p in sorted(self.asks)[self.depth:]:
                del self.asks[p]

    def top(self, n=10):
        return (sorted(self.bids.items(), reverse=True)[:n], sorted(self.asks.items())[:n])

    def checksum(self):
        bids, asks = self.top(10)
        s = "".join(_ck_fmt(p) + _ck_fmt(q) for p, q in asks) + "".join(_ck_fmt(p) + _ck_fmt(q) for p, q in bids)
        return zlib.crc32(s.encode("ascii")) & 0xFFFFFFFF


# --------------------------------------------------------------------------- Kraken Futures book
class KFBook(object):
    """Price-level book with sorted price arrays (best bid = bp[-1], best ask = ap[0])."""

    def __init__(self):
        self.bid, self.ask = {}, {}
        self.bp, self.ap = [], []

    def load(self, bids, asks):
        self.bid = dict((float(x["price"]), float(x["qty"])) for x in bids if float(x["qty"]) > 0)
        self.ask = dict((float(x["price"]), float(x["qty"])) for x in asks if float(x["qty"]) > 0)
        self.bp = sorted(self.bid)
        self.ap = sorted(self.ask)

    def set(self, side, price, qty):
        """Set absolute level quantity; returns the previous quantity (0 if absent)."""
        d, arr = (self.bid, self.bp) if side == "buy" else (self.ask, self.ap)
        old = d.get(price, 0.0)
        if qty <= 0:
            if price in d:
                del d[price]
                i = bisect.bisect_left(arr, price)
                if i < len(arr) and arr[i] == price:
                    arr.pop(i)
        else:
            if price not in d:
                bisect.insort(arr, price)
            d[price] = qty
        return old

    def qty(self, side, price):
        return (self.bid if side == "buy" else self.ask).get(price, 0.0)

    def best_bid(self):
        return self.bp[-1] if self.bp else None

    def best_ask(self):
        return self.ap[0] if self.ap else None

    def top(self, n=5):
        bids = [(p, self.bid[p]) for p in reversed(self.bp[-n:])]
        asks = [(p, self.ask[p]) for p in self.ap[:n]]
        return bids, asks


class Event(object):
    __slots__ = ("kind", "s", "w", "m", "c", "t", "d")

    def __init__(self, kind, s, w, m, c, t, d):
        self.kind, self.s, self.w, self.m, self.c, self.t, self.d = kind, s, w, m, c, t, d

    def __repr__(self):
        return "Event(%s %s t=%s %r)" % (self.kind, self.s, self.t, self.d)


class KFReplay(object):
    """Iterate Kraken Futures records as events, maintaining one book per product.

    Event kinds and ``d`` payloads:
      snapshot  None                                book reloaded (valid from here)
      delta     (side, price, new_qty, old_qty)     applied to a valid book
      trade     dict(price, qty, side=taker side, uid, seq, type, snap=bool)
                snap=True: first seen inside a trade_snapshot (may predate the stream)
      ticker    the raw ticker dict (bid, ask, bid_size, ask_size, markPrice, index,
                funding_rate, relative_funding_rate, time, ...)
      gap       dict(why, expected, got)            book invalid until next snapshot
      marker    the marker record (connect, disconnect, clock_jump, resync, ...)
    ``t`` is the exchange timestamp in ms; ``w``/``m`` local wall/monotonic ns.
    """

    def __init__(self, records, symbols=None, uid_memory=500000):
        self.records = records
        self.symbols = set(symbols) if symbols else None
        self.books = collections.defaultdict(KFBook)
        self.valid = collections.defaultdict(bool)
        self.seq = {}
        self.uids = set()
        self.uid_q = collections.deque()
        self.uid_memory = uid_memory
        self.stats = collections.Counter()

    def _new_uid(self, u):
        if u is None:
            return True
        if u in self.uids:
            return False
        self.uids.add(u)
        self.uid_q.append(u)
        if len(self.uid_q) > self.uid_memory:
            self.uids.discard(self.uid_q.popleft())
        return True

    def _invalidate_all(self):
        for s in list(self.valid):
            self.valid[s] = False
        self.seq = {}

    def __iter__(self):
        want = self.symbols
        for rec in self.records:
            w, m, c = rec.get("w"), rec.get("m"), rec.get("c")
            if "mk" in rec:
                if rec["mk"] in ("connect", "disconnect", "clock_jump"):
                    self._invalidate_all()
                elif rec["mk"] == "resync" and rec.get("s") in self.valid:
                    self.valid[rec["s"]] = False
                yield Event("marker", rec.get("s"), w, m, c, None, rec)
                continue
            msg = rec.get("r")
            if not isinstance(msg, dict) or "event" in msg:   # info / subscribed / error
                continue
            feed = msg.get("feed")
            s = msg.get("product_id")
            if want is not None and s not in want:
                continue
            if feed == "book":
                self.stats["deltas"] += 1
                sq = msg.get("seq")
                if not self.valid[s]:
                    self.stats["deltas_skipped"] += 1
                    continue
                if sq != self.seq.get(s, -2) + 1:
                    self.valid[s] = False
                    self.stats["gaps"] += 1
                    yield Event("gap", s, w, m, c, msg.get("timestamp"),
                                {"why": "seq", "expected": self.seq.get(s, -2) + 1, "got": sq})
                    continue
                self.seq[s] = sq
                side, p, q = msg["side"], float(msg["price"]), float(msg["qty"])
                old = self.books[s].set(side, p, q)
                yield Event("delta", s, w, m, c, msg.get("timestamp"), (side, p, q, old))
            elif feed == "book_snapshot":
                self.stats["snapshots"] += 1
                self.books[s].load(msg.get("bids", []), msg.get("asks", []))
                self.valid[s] = True
                self.seq[s] = msg.get("seq")
                yield Event("snapshot", s, w, m, c, msg.get("timestamp"), None)
            elif feed in ("trade", "trade_snapshot"):
                rows = msg.get("trades", []) if feed == "trade_snapshot" else [msg]
                if feed == "trade_snapshot":
                    rows = sorted(rows, key=lambda x: (x.get("seq") or 0))
                for x in rows:
                    if not self._new_uid(x.get("uid")):
                        self.stats["dup_trades"] += 1
                        continue
                    self.stats["trades"] += 1
                    yield Event("trade", x.get("product_id", s), w, m, c, x.get("time"),
                                {"price": float(x["price"]), "qty": float(x["qty"]), "side": x.get("side"),
                                 "uid": x.get("uid"), "seq": x.get("seq"), "type": x.get("type"),
                                 "snap": feed == "trade_snapshot"})
            elif feed == "ticker":
                self.stats["tickers"] += 1
                yield Event("ticker", s, w, m, c, msg.get("time"), msg)

    def top(self, s, n=5):
        return self.books[s].top(n) if self.valid[s] else None


# --------------------------------------------------------------------------- Binance USD-M book
class BNBook(object):
    """Price-level book keyed by exact Decimal prices (Binance sends fixed-precision strings)."""

    def __init__(self):
        self.bid, self.ask = {}, {}

    def load(self, bids, asks):
        self.bid = dict((decimal.Decimal(p), decimal.Decimal(q)) for p, q in bids if decimal.Decimal(q) > 0)
        self.ask = dict((decimal.Decimal(p), decimal.Decimal(q)) for p, q in asks if decimal.Decimal(q) > 0)

    def apply(self, side, levels):
        book = self.bid if side == "b" else self.ask
        for p, q in levels:
            p, q = decimal.Decimal(p), decimal.Decimal(q)
            if q == 0:
                book.pop(p, None)    # removing an absent level is normal (docs step 9)
            else:
                book[p] = q

    def top(self, n=5):
        bids = sorted(self.bid.items(), reverse=True)[:n]
        asks = sorted(self.ask.items())[:n]
        return bids, asks


class BNReplay(object):
    """Rebuild Binance USD-M books from ``bn`` records (record_l2.BinanceFutures).

    Rules of "How to manage a local order book correctly" (developers.binance.com, USD-M
    futures, websocket market streams), applied literally:
      * diff events received while a symbol has no valid book are buffered (steps 1-2);
      * a ``snapshot`` marker (REST depth, ``lastUpdateId`` = L) loads the book (step 3);
      * buffered and later events with u < L are dropped (step 4);
      * the first processed event must have U <= L <= u, else ``bridge`` gap (step 5);
      * every later event must have pu == previous u, else ``gap`` (step 6) and the symbol
        waits, buffering again, for the next snapshot marker;
      * quantities are absolute; 0 removes the level (steps 7-9).
    A snapshot marker that arrives while the book is valid (the recorder's periodic refresh)
    is not used for the book; it is reported as a ``check`` event with ``d`` =
    (lastUpdateId, matches) where matches compares it with the rebuilt book if the last
    applied u equals its lastUpdateId, else None.
    connect/disconnect/clock_jump markers invalidate every book.

    Event kinds: snapshot, delta (d = the depthUpdate dict), drop (u < L), bridge, gap, check,
    trade (aggTrade dict), ticker (bookTicker dict), mark (markPriceUpdate dict), marker.
    ``t`` is the event time E (ms).
    """

    def __init__(self, records, symbols=None, buffer_limit=100000):
        self.records = records
        self.symbols = set(symbols) if symbols else None
        self.books = collections.defaultdict(BNBook)
        self.valid = collections.defaultdict(bool)
        self.last_u = {}
        self.anchor = {}             # symbol -> lastUpdateId awaiting its bridge event
        self.buffer = collections.defaultdict(list)
        self.buffer_limit = buffer_limit
        self.stats = collections.Counter()

    def _invalidate_all(self):
        for s in list(self.valid):
            self.valid[s] = False
        self.anchor = {}
        self.last_u = {}
        self.buffer = collections.defaultdict(list)

    def _depth(self, s, d, w, m, c):
        """Apply one diff event to a book that has been loaded from a snapshot."""
        u, U, pu = d["u"], d["U"], d.get("pu")
        t = d.get("E")
        if s in self.anchor:
            L = self.anchor[s]
            if u < L:
                self.stats["dropped"] += 1
                yield Event("drop", s, w, m, c, t, d)
                return
            if U > L:
                self.stats["bridge_missing"] += 1
                self.valid[s] = False
                del self.anchor[s]
                self.buffer[s].append((w, m, c, d))   # may bridge the next snapshot
                yield Event("bridge", s, w, m, c, t, {"lastUpdateId": L, "U": U, "u": u})
                return
            del self.anchor[s]
        elif pu != self.last_u.get(s):
            self.stats["gaps"] += 1
            self.valid[s] = False
            self.buffer[s].append((w, m, c, d))
            yield Event("gap", s, w, m, c, t, {"expected": self.last_u.get(s), "got": pu})
            return
        book = self.books[s]
        book.apply("b", d.get("b", []))
        book.apply("a", d.get("a", []))
        self.last_u[s] = u
        self.stats["deltas"] += 1
        yield Event("delta", s, w, m, c, t, d)

    def __iter__(self):
        want = self.symbols
        for rec in self.records:
            w, m, c = rec.get("w"), rec.get("m"), rec.get("c")
            if "mk" in rec:
                kind = rec["mk"]
                if kind in ("connect", "disconnect", "clock_jump"):
                    self._invalidate_all()
                elif kind == "snapshot" and (want is None or rec.get("s") in want):
                    s = rec["s"]
                    body = json.loads(rec["body"])
                    L = body["lastUpdateId"]
                    if self.valid[s] and s not in self.anchor:
                        same = None
                        if self.last_u.get(s) == L:
                            ref = BNBook()
                            ref.load(body["bids"], body["asks"])
                            same = ref.bid == self.books[s].bid and ref.ask == self.books[s].ask
                        self.stats["checks"] += 1
                        yield Event("check", s, w, m, c, body.get("E"), (L, same))
                        continue
                    self.books[s].load(body["bids"], body["asks"])
                    self.valid[s] = True
                    self.anchor[s] = L
                    self.last_u.pop(s, None)
                    self.stats["snapshots"] += 1
                    yield Event("snapshot", s, w, m, c, body.get("E"), {"lastUpdateId": L})
                    pending, self.buffer[s] = self.buffer[s], []
                    for bw, bm, bc, d in pending:
                        if not self.valid[s]:
                            self.buffer[s].append((bw, bm, bc, d))
                            continue
                        for ev in self._depth(s, d, bw, bm, bc):
                            yield ev
                    continue
                yield Event("marker", rec.get("s"), w, m, c, None, rec)
                continue
            msg = rec.get("r")
            d = msg.get("data") if isinstance(msg, dict) else None
            if not isinstance(d, dict):
                continue
            s = d.get("s")
            if want is not None and s not in want:
                continue
            e = d.get("e")
            if e == "depthUpdate":
                if not self.valid[s]:
                    buf = self.buffer[s]
                    buf.append((w, m, c, d))
                    if len(buf) > self.buffer_limit:
                        del buf[0]
                        self.stats["buffer_overflow"] += 1
                    continue
                for ev in self._depth(s, d, w, m, c):
                    yield ev
            elif e == "aggTrade":
                self.stats["trades"] += 1
                yield Event("trade", s, w, m, c, d.get("E"), d)
            elif e == "bookTicker":
                self.stats["tickers"] += 1
                yield Event("ticker", s, w, m, c, d.get("E"), d)
            elif e == "markPriceUpdate":
                self.stats["marks"] += 1
                yield Event("mark", s, w, m, c, d.get("E"), d)

    def top(self, s, n=5):
        return self.books[s].top(n) if self.valid[s] else None


# --------------------------------------------------------------------------- consistency
class Consistency(object):
    """Compare every Kraken Futures ticker's bid/ask with the rebuilt book.

    * at_arrival: the book state at the point in the stream where the ticker arrived.
    * window: any rebuilt top-of-book within +-``tol_ms`` (exchange time) of the ticker's
      ``time`` (the ticker and book feeds are not published atomically).
    Crossing is counted on settled states only (after the last delta with a given exchange
    timestamp), because a single price move arrives as several per-level deltas.
    """

    def __init__(self, tol_ms=1000):
        self.tol = tol_ms
        self.hist = collections.defaultdict(collections.deque)   # s -> (t, bb, ba)
        self.pending = collections.defaultdict(collections.deque)
        self.last_t = {}
        self.cur = {}
        self.n = collections.Counter()

    def feed(self, ev, rep):
        s = ev.s
        if ev.kind in ("delta", "snapshot"):
            b = rep.books[s]
            st = (ev.t, b.best_bid(), b.best_ask())
            lt = self.last_t.get(s)
            if lt is not None and ev.t != lt and s in self.cur:
                self._settle(s, self.cur[s])
            self.cur[s] = st
            self.last_t[s] = ev.t
            self._flush(s, ev.t)
        elif ev.kind == "gap" or (ev.kind == "marker" and ev.d.get("mk") in ("connect", "disconnect", "clock_jump")):
            for k in ([s] if s else list(self.cur)):
                self.cur.pop(k, None)
                self.last_t.pop(k, None)
        elif ev.kind == "ticker":
            d = ev.d
            if d.get("bid") is None or d.get("ask") is None or not rep.valid[s]:
                self.n["ticker_no_book"] += 1
                return
            self.n["tickers"] += 1
            b = rep.books[s]
            if b.best_bid() == float(d["bid"]) and b.best_ask() == float(d["ask"]):
                self.n["at_arrival"] += 1
            self.pending[s].append((ev.t, float(d["bid"]), float(d["ask"])))

    def _settle(self, s, st):
        t, bb, ba = st
        self.n["settled"] += 1
        if bb is not None and ba is not None and bb >= ba:
            self.n["crossed"] += 1
        self.hist[s].append(st)

    def _flush(self, s, now, final=False):
        pend, hist = self.pending[s], self.hist[s]
        while pend and (final or now > pend[0][0] + self.tol):
            t, bid, ask = pend.popleft()
            ok = any(abs(ht - t) <= self.tol and hb == bid and ha == ask for ht, hb, ha in hist)
            cur = self.cur.get(s)
            if not ok and cur and abs(cur[0] - t) <= self.tol and cur[1] == bid and cur[2] == ask:
                ok = True
            self.n["window"] += ok
        if final:
            return
        floor = (pend[0][0] if pend else now) - self.tol - 1
        while hist and hist[0][0] < floor:
            hist.popleft()

    def finish(self):
        for s in list(self.pending):
            if s in self.cur:
                self._settle(s, self.cur[s])
            self._flush(s, None, final=True)
        return dict(self.n)


# --------------------------------------------------------------------------- queue estimate
# Kraken Futures trade ``type`` (docs: futures-websocket/trade): fill, liquidation,
# termination, block. Only fills and liquidations match against the order book.
BOOK_TRADE_TYPES = frozenset([None, "fill", "liquidation"])


class QueueEstimate(object):
    """Conservative position of a hypothetical resting order (see module docstring).

    side: "buy" = our bid, "sell" = our ask. ``level`` = visible quantity at our price when
    we join. Times are exchange ms. Feed with ``on_level(t, new_qty)`` for every book change
    at our (side, price) and ``on_trade(t, price, qty, taker_side)`` for every trade."""

    def __init__(self, side, price, qty, t, level, match_ms=2000):
        if side not in ("buy", "sell"):
            raise ValueError("side must be buy or sell")
        self.side, self.price, self.qty, self.t0 = side, float(price), float(qty), t
        self.level = float(level)
        self.ahead = float(level)
        self.filled = 0.0
        self.match_ms = match_ms
        self.pend_trade = collections.deque()   # [t, qty] traded, book decrease not yet seen
        self.pend_dec = collections.deque()     # [t, qty] book decrease, not (yet) explained
        self.fill_events = []
        self.history = [(t, self.ahead, self.filled)]

    @property
    def remaining(self):
        return self.qty - self.filled

    @property
    def done(self):
        return self.filled >= self.qty - 1e-12

    def _total(self, q):
        return sum(x[1] for x in q)

    def behind(self):
        """Visible quantity queued behind us (true level net of pending matches)."""
        lstar = self.level + self._total(self.pend_dec) - self._total(self.pend_trade)
        return max(0.0, lstar - self.ahead)

    def _expire(self, t):
        if t is None:
            return
        while self.pend_dec and t - self.pend_dec[0][0] > self.match_ms:
            _, x = self.pend_dec[0]
            beh = self.behind()                  # before removing x from the true level
            self.pend_dec.popleft()
            from_ahead = max(0.0, x - beh)       # cancels hit the queue behind us first
            self.ahead = max(0.0, self.ahead - from_ahead)
        while self.pend_trade and t - self.pend_trade[0][0] > self.match_ms:
            self.pend_trade.popleft()            # its decrease was netted into an increase

    def on_level(self, t, new_qty, rx=None):
        rx = t if rx is None else rx
        self._expire(rx)
        d = float(new_qty) - self.level
        self.level = float(new_qty)
        if d < 0:
            dec = -d
            while dec > 1e-12 and self.pend_trade:
                m = min(dec, self.pend_trade[0][1])
                self.pend_trade[0][1] -= m
                dec -= m
                if self.pend_trade[0][1] <= 1e-12:
                    self.pend_trade.popleft()
            if dec > 1e-12:
                self.pend_dec.append([rx, dec])
        self.history.append((t, self.ahead, self.filled))

    def on_trade(self, t, price, qty, taker_side, rx=None, ttype=None):
        rx = t if rx is None else rx
        self._expire(rx)
        if ttype not in BOOK_TRADE_TYPES:
            return          # block / termination trades do not execute against the book
        if t is not None and self.t0 is not None and t <= self.t0:
            # Executed before we joined. Trade messages arrive after the book delta they
            # caused, so that decrease is usually already in ``level`` at placement:
            # counting the trade again would shorten the queue ahead of us twice.
            return
        ours = (self.side == "buy" and taker_side == "sell") or (self.side == "sell" and taker_side == "buy")
        if not ours or self.done:
            return
        price, qty = float(price), float(qty)
        through = price < self.price if self.side == "buy" else price > self.price
        if through:
            f = self.remaining
            self.filled = self.qty
            self.fill_events.append((t, f, "through"))
        elif price == self.price:
            a = min(qty, self.ahead)
            self.ahead -= a
            excess = qty - a
            if excess > 1e-12:
                f = min(excess, self.remaining)
                self.filled += f
                self.fill_events.append((t, f, "queue"))
            q = qty                                  # the real book loses the full trade
            while q > 1e-12 and self.pend_dec:
                m = min(q, self.pend_dec[0][1])
                self.pend_dec[0][1] -= m
                q -= m
                if self.pend_dec[0][1] <= 1e-12:
                    self.pend_dec.popleft()
            if q > 1e-12:
                self.pend_trade.append([rx, q])
        else:
            return
        self.history.append((t, self.ahead, self.filled))

    def abandon(self):
        """Stop: forget pending matches without crediting any cancellation (conservative)."""
        self.pend_dec.clear()
        self.pend_trade.clear()

    def finish(self, rx):
        """Settle everything still pending (as if ``match_ms`` had passed after ``rx``)."""
        self._expire(rx + self.match_ms + 1 if rx is not None else None)


def _invalidating(ev):
    """'end' for the recorder's own shutdown, 'book_invalid' for a gap/reconnect/clock jump."""
    if ev.kind == "gap":
        return "book_invalid"
    if ev.kind == "marker":
        k = ev.d.get("mk")
        if k == "disconnect" and ev.d.get("reason") == "stop" or k == "end":
            return "end"
        if k in ("connect", "disconnect", "clock_jump"):
            return "book_invalid"
    return None


def estimate_queue(events, rep, s, side, price, qty, t0, horizon_ms=None, match_ms=2000,
                   skip_snapshot_trades=True):
    """Place a hypothetical order at exchange time ``t0`` (ms) and follow it through
    ``events`` (an iterator over ``rep``). Returns (QueueEstimate or None, status) where status
    is "filled", "horizon", "end", "book_invalid" (a gap/reconnect made the level unknown)
    or "marketable" (the price would have crossed the book at placement).

    Expiry of unmatched decreases runs on local receive time (``ev.w``). When the estimate
    stops, decreases still waiting for a trade are dropped, not credited as cancellations."""
    qe = None
    for ev in events:
        if ev.s != s and ev.kind != "marker":
            continue
        rx = ev.w / 1e6 if ev.w is not None else ev.t
        if qe is None:
            if ev.t is None or ev.t < t0 or not rep.valid[s] or ev.kind not in ("delta", "snapshot", "ticker", "trade"):
                continue
            b = rep.books[s]
            bb, ba = b.best_bid(), b.best_ask()
            if (side == "buy" and ba is not None and price >= ba) or (side == "sell" and bb is not None and price <= bb):
                return None, "marketable"
            qe = QueueEstimate(side, price, qty, ev.t, b.qty(side, float(price)), match_ms)
            continue
        if horizon_ms is not None and ev.t is not None and ev.t > qe.t0 + horizon_ms:
            qe.abandon()
            return qe, "horizon"
        if ev.kind == "delta":
            sd, p, q, _ = ev.d
            if sd == side and p == qe.price:
                qe.on_level(ev.t, q, rx)
            else:
                qe._expire(rx)
        elif ev.kind == "trade":
            if skip_snapshot_trades and ev.d["snap"]:
                continue
            qe.on_trade(ev.t, ev.d["price"], ev.d["qty"], ev.d["side"], rx, ev.d.get("type"))
            if qe.done:
                return qe, "filled"
        elif _invalidating(ev):
            qe.abandon()
            return qe, _invalidating(ev)
    if qe is not None:
        qe.abandon()
        return qe, "end"
    return None, "end"


def estimate_many(rep, s, placements, horizon_ms, match_ms=2000, skip_snapshot_trades=True):
    """One pass over ``rep`` (a fresh KFReplay) following many hypothetical orders on
    symbol ``s``. placements: iterable of (t0_ms, side, price, qty), sorted by t0; price None =
    join the best price on our side at placement. Returns [(t0, side, price, QueueEstimate or
    None, status)] with the statuses of ``estimate_queue``."""
    todo = collections.deque(sorted(placements, key=lambda x: x[0]))
    live, out = [], []
    for ev in rep:
        if ev.s != s and ev.kind != "marker":
            continue
        rx = ev.w / 1e6 if ev.w is not None else ev.t
        invalid = _invalidating(ev)
        still = []
        for item in live:
            t0, side, price, qe = item
            if invalid:
                qe.abandon()
                out.append((t0, side, price, qe, invalid))
                continue
            if ev.t is not None and ev.t > qe.t0 + horizon_ms:
                qe.abandon()
                out.append((t0, side, price, qe, "horizon"))
                continue
            if ev.kind == "delta":
                sd, p, q, _ = ev.d
                if sd == side and p == qe.price:
                    qe.on_level(ev.t, q, rx)
                else:
                    qe._expire(rx)
            elif ev.kind == "trade" and not (skip_snapshot_trades and ev.d["snap"]):
                qe.on_trade(ev.t, ev.d["price"], ev.d["qty"], ev.d["side"], rx, ev.d.get("type"))
                if qe.done:
                    out.append((t0, side, price, qe, "filled"))
                    continue
            still.append(item)
        live = still
        while todo and ev.t is not None and ev.t >= todo[0][0] and ev.kind in ("delta", "snapshot", "ticker", "trade"):
            t0, side, price, qty = todo.popleft()
            if not rep.valid[s]:
                out.append((t0, side, price, None, "book_invalid"))
                continue
            b = rep.books[s]
            bb, ba = b.best_bid(), b.best_ask()
            if price is None:
                price = bb if side == "buy" else ba
            if price is None or (side == "buy" and ba is not None and price >= ba) or \
                    (side == "sell" and bb is not None and price <= bb):
                out.append((t0, side, price, None, "marketable"))
                continue
            live.append((t0, side, price, QueueEstimate(side, price, qty, ev.t, b.qty(side, float(price)), match_ms)))
    for t0, side, price, qe in live:
        qe.abandon()
        out.append((t0, side, price, qe, "end"))
    for t0, side, price, qty in todo:
        out.append((t0, side, price, None, "end"))
    return out


# --------------------------------------------------------------------------- normalisers
def iso_ns(s):
    """'2026-11-13T00:17:06.008512Z' -> epoch ns (int, exact)."""
    import calendar
    s = s.rstrip("Z")
    frac = "0"
    if "." in s:
        s, frac = s.split(".", 1)
    sec = calendar.timegm((int(s[0:4]), int(s[5:7]), int(s[8:10]), int(s[11:13]),
                           int(s[14:16]), int(s[17:19]), 0, 0, 0))
    return sec * 10 ** 9 + int((frac + "000000000")[:9])


def exchange_times(src, msg):
    """[(kind, symbol, exchange time ns)] for one message, for latency/clock comparisons.
    kf: integer ms fields (book ``timestamp``, trade/ticker/heartbeat ``time``);
    cb: ISO-8601 microseconds ``time``; ks: ISO-8601 microseconds ``timestamp`` in each data row."""
    out = []
    if src == "kf":
        f = msg.get("feed")
        if f in ("book", "book_snapshot") and msg.get("timestamp") is not None:
            out.append((f, msg.get("product_id"), int(msg["timestamp"]) * 10 ** 6))
        elif f in ("trade", "ticker", "heartbeat") and msg.get("time") is not None:
            out.append((f, msg.get("product_id"), int(msg["time"]) * 10 ** 6))
    elif src == "cb":
        t = msg.get("type")
        if t in ("ticker", "match", "last_match", "heartbeat") and msg.get("time"):
            out.append((t, msg.get("product_id"), iso_ns(msg["time"])))
    elif src in ("bn", "bm"):
        d = msg.get("data")
        if isinstance(d, dict) and d.get("E") is not None:
            out.append((d.get("e"), d.get("s"), int(d["E"]) * 10 ** 6))
    elif src == "ks":
        ch = msg.get("channel")
        if ch in ("ticker", "trade", "book"):
            k = ch + ("_snapshot" if msg.get("type") == "snapshot" else "")
            for d in msg.get("data", []):
                if d.get("timestamp"):
                    out.append((k, d.get("symbol"), iso_ns(d["timestamp"])))
    return out


def iter_quotes_trades(root, src):
    """Normalised top-of-book quotes and trades from cb/ks/kf records for lead-lag work:
    yields (kind, symbol, exchange_ns, wall_ns, mono_ns, fields). kind "quote": bid, ask,
    bq, aq; kind "trade": price, qty, side (TAKER side; Coinbase match.side is the maker side
    and is flipped here). Trades are de-duplicated by trade id across reconnect snapshots."""
    seen = set()
    for rec in iter_records(root, src):
        msg = rec.get("r")
        if not isinstance(msg, dict):
            continue
        w, m = rec["w"], rec["m"]
        if src == "cb":
            t = msg.get("type")
            if t == "ticker" and msg.get("best_bid"):
                yield ("quote", msg["product_id"], iso_ns(msg["time"]), w, m,
                       {"bid": float(msg["best_bid"]), "ask": float(msg["best_ask"]),
                        "bq": float(msg.get("best_bid_size") or 0), "aq": float(msg.get("best_ask_size") or 0)})
            elif t in ("match", "last_match"):
                k = (msg["product_id"], msg["trade_id"])
                if k in seen:
                    continue
                seen.add(k)
                yield ("trade", msg["product_id"], iso_ns(msg["time"]), w, m,
                       {"price": float(msg["price"]), "qty": float(msg["size"]),
                        "side": "buy" if msg.get("side") == "sell" else "sell", "id": msg["trade_id"],
                        "replayed": t == "last_match"})
        elif src == "ks":
            ch = msg.get("channel")
            if ch == "ticker":
                for d in msg.get("data", []):
                    yield ("quote", d["symbol"], iso_ns(d["timestamp"]), w, m,
                           {"bid": d["bid"], "ask": d["ask"], "bq": d.get("bid_qty"), "aq": d.get("ask_qty")})
            elif ch == "trade":
                for d in msg.get("data", []):
                    k = (d["symbol"], d["trade_id"])
                    if k in seen:
                        continue
                    seen.add(k)
                    yield ("trade", d["symbol"], iso_ns(d["timestamp"]), w, m,
                           {"price": d["price"], "qty": d["qty"], "side": d["side"], "id": d["trade_id"],
                            "replayed": msg.get("type") == "snapshot"})
        elif src == "kf":
            f = msg.get("feed")
            if f == "ticker" and msg.get("bid") is not None:
                yield ("quote", msg["product_id"], int(msg["time"]) * 10 ** 6, w, m,
                       {"bid": msg["bid"], "ask": msg["ask"], "bq": msg.get("bid_size"), "aq": msg.get("ask_size"),
                        "mark": msg.get("markPrice"), "index": msg.get("index"),
                        "funding": msg.get("relative_funding_rate")})
            elif f == "trade":
                k = msg.get("uid")
                if k in seen:
                    continue
                seen.add(k)
                yield ("trade", msg["product_id"], int(msg["time"]) * 10 ** 6, w, m,
                       {"price": msg["price"], "qty": msg["qty"], "side": msg["side"], "id": msg.get("seq")})


# --------------------------------------------------------------------------- trial report
def _pct(v, qs=(0.01, 0.1, 0.5, 0.9, 0.99)):
    if not v:
        return ["-"] * len(qs)
    v = sorted(v)
    return ["%.1f" % v[min(len(v) - 1, int(q * len(v)))] for q in qs]


LAG_KINDS = ("book", "trade", "heartbeat", "match")


def report(root, out=sys.stdout, run=None):
    srcs = [s for s in ("kf", "cb", "ks") if list_files(root, s, run)]
    w = out.write
    w("# L2 trial report: %s%s\n\n" % (root, " (run %s)" % run if run else ""))
    w("| source | files | MB (gz) | messages | span s | msg/s | gaps | reconnects | lag reconnects | clock jumps | stalls | resyncs | rejected |\n")
    w("|---|---|---|---|---|---|---|---|---|---|---|---|---|\n")
    lat = {}
    kinds = {}
    per_conn = {}
    for s in srcs:
        files = list_files(root, s, run)
        per_conn[s] = collections.defaultdict(list)
        size = sum(os.path.getsize(p) for p in files)
        n = 0
        w0 = w1 = None
        mk = collections.Counter()
        gk = collections.Counter()
        lat[s] = collections.defaultdict(list)
        kinds[s] = collections.Counter()
        for rec in iter_records(files):
            if "mk" in rec:
                mk[rec["mk"]] += 1
                if rec["mk"] == "gap":
                    gk[rec.get("kind")] += 1
                continue
            n += 1
            w0 = rec["w"] if w0 is None else w0
            w1 = rec["w"]
            msg = rec.get("r")
            if isinstance(msg, dict):
                kinds[s][msg.get("feed") or msg.get("type") or msg.get("channel") or msg.get("event") or msg.get("method")] += 1
                for k, sym, ex in exchange_times(s, msg):
                    lat[s][k].append((rec["w"] - ex) / 1e6)
                    if k in LAG_KINDS:
                        per_conn[s][(rec.get("run_hint"), rec["c"])].append((rec["w"] - ex) / 1e6)
        span = (w1 - w0) / 1e9 if n > 1 else 0
        w("| %s | %d | %.2f | %d | %.0f | %.1f | %d %s | %d | %d | %d | %d | %d | %d |\n" % (
            s, len(files), size / 2 ** 20, n, span, n / span if span else 0, mk["gap"],
            dict(gk) if gk else "", max(0, mk["connect"] - mk["start"]), mk["lag"], mk["clock_jump"],
            mk["stall"], mk["resync"], mk["rejected"]))
    w("\n## Message kinds\n\n")
    for s in srcs:
        w("- %s: %s\n" % (s, ", ".join("%s %d" % kv for kv in kinds[s].most_common())))
    w("\n## Receive delay = local wall receive time - exchange timestamp (ms)\n\n")
    w("Includes the unknown offset between this machine's clock and the venue's clock.\n\n")
    w("| source | kind | n | p1 | p10 | p50 | p90 | p99 |\n|---|---|---|---|---|---|---|---|\n")
    for s in srcs:
        for k, v in sorted(lat[s].items()):
            w("| %s | %s | %d | %s |\n" % (s, k, len(v), " | ".join(_pct(v))))
    w("\n## Receive delay per connection (book/trade/heartbeat/match only, ms)\n\n")
    w("| source | connection | n | p50 | p99 | max |\n|---|---|---|---|---|---|\n")
    for s in srcs:
        for (_, c), v in sorted(per_conn[s].items(), key=lambda kv: kv[0][1]):
            v.sort()
            w("| %s | %s | %d | %.1f | %.1f | %.1f |\n" % (s, c, len(v), v[len(v) // 2], v[int(0.99 * (len(v) - 1))], v[-1]))
    if "kf" in srcs:
        rep = KFReplay(iter_records(list_files(root, "kf", run)))
        cons = Consistency(tol_ms=1000)
        for ev in rep:
            cons.feed(ev, rep)
        n = cons.finish()
        st = rep.stats
        w("\n## Kraken Futures book rebuild\n\n")
        w("- snapshots %d, deltas %d (skipped while invalid %d), seq gaps %d, trades %d (dup across snapshots %d), tickers %d\n" % (
            st["snapshots"], st["deltas"], st["deltas_skipped"], st["gaps"], st["trades"], st["dup_trades"], st["tickers"]))
        t = n.get("tickers", 0)
        w("- settled book states %d, crossed %d\n" % (n.get("settled", 0), n.get("crossed", 0)))
        if t:
            w("- ticker bid/ask == rebuilt best bid/ask at arrival: %d / %d = %.2f %%\n" % (n.get("at_arrival", 0), t, 100.0 * n.get("at_arrival", 0) / t))
            w("- ... within +-1000 ms exchange time: %d / %d = %.2f %%\n" % (n.get("window", 0), t, 100.0 * n.get("window", 0) / t))
        w("- tickers without a valid book %d\n" % n.get("ticker_no_book", 0))


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    if len(argv) in (2, 3) and argv[0] == "report":
        report(os.path.expanduser(argv[1]), run=argv[2] if len(argv) == 3 else None)
        return 0
    print(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main())

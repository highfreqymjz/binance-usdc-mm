#!/usr/bin/env python3
"""Read record_l2.py output and rebuild books; conservative queue-position estimate.

  python3 l2book.py report ./data/l2

For Binance snapshots and depth updates use BNReplay(iter_records(root, "bn")).
The bm stream holds public trade and mark-price events. Replay preserves
connection boundaries and invalidates the book on sequence gaps.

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
    executed Binance aggTrade records.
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


class Event(object):
    __slots__ = ("kind", "s", "w", "m", "c", "t", "d")

    def __init__(self, kind, s, w, m, c, t, d):
        self.kind, self.s, self.w, self.m, self.c, self.t, self.d = kind, s, w, m, c, t, d

    def __repr__(self):
        return "Event(%s %s t=%s %r)" % (self.kind, self.s, self.t, self.d)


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


# --------------------------------------------------------------------------- queue estimate
# Binance aggTrade records represent executed trades.
BOOK_TRADE_TYPES = frozenset([None])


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
    """One pass over ``rep`` (a fresh BNReplay) following many hypothetical orders on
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
def exchange_times(src, msg):
    """Return Binance event timestamps used by the recorder's latency report."""
    if src not in ("bn", "bm"):
        return []
    data = msg.get("data")
    if isinstance(data, dict) and data.get("E") is not None:
        return [(data.get("e"), data.get("s"), int(data["E"]) * 10 ** 6)]
    return []


# --------------------------------------------------------------------------- trial report
def _pct(v, qs=(0.01, 0.1, 0.5, 0.9, 0.99)):
    if not v:
        return ["-"] * len(qs)
    v = sorted(v)
    return ["%.1f" % v[min(len(v) - 1, int(q * len(v)))] for q in qs]


LAG_KINDS = ("depthUpdate", "aggTrade", "book", "trade", "heartbeat", "match")


def report(root, out=sys.stdout, run=None):
    srcs = [s for s in ("bn", "bm") if list_files(root, s, run)]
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
                payload = msg.get("data")
                kind = payload.get("e") if isinstance(payload, dict) else None
                kinds[s][kind or msg.get("feed") or msg.get("type") or msg.get("channel") or msg.get("event") or msg.get("method")] += 1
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


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    if len(argv) in (2, 3) and argv[0] == "report":
        report(os.path.expanduser(argv[1]), run=argv[2] if len(argv) == 3 else None)
        return 0
    print(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main())

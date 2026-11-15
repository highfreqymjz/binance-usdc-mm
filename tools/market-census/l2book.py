#!/usr/bin/env python3
"""Read real Binance public recordings and independently rebuild observable L2 books.

  python3 l2book.py report ./data/l2

BNReplay follows actual depth snapshots/deltas and invalidates on feed gaps.
It never invents own orders, queue priority, fills or trading profit.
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

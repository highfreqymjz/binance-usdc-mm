"""Read collected data into memory for analyze.py.

Two readers produce the same ``Dataset``:
  * ``load_unified(dir)``  -- files written by collect.py (format in venues/common.py)
  * ``load_legacy_kraken(dir)`` -- READ-ONLY reader for the 2026-11-11 Kraken census
    (~/Projects/kraken-census/data: tickers-*.ndjson.gz, trades-*.ndjson.gz). It never
    writes to that directory.

Book times are exchange timestamps (Kraken serverTime / Binance premiumIndex.time) so they
share a clock with trade timestamps. ``until`` (epoch s) drops records whose local receive
time is later, which freezes a dataset that is still being written.
"""
import collections
import glob
import os

from venues.common import iter_ndjson_gz, iso_to_epoch


class Book(object):
    __slots__ = ("T", "B", "A", "BQ", "AQ", "MK", "IX", "FR", "M")

    def __init__(self):
        for k in self.__slots__:
            setattr(self, k, [])

    def add(self, t, b, a, bq, aq, mk, ix, fr):
        if self.T and t <= self.T[-1]:
            if t == self.T[-1]:  # same exchange timestamp: keep the newest values
                for k, v in zip(("B", "A", "BQ", "AQ", "MK", "IX", "FR", "M"),
                                (b, a, bq or 0, aq or 0, mk, ix, fr, (a + b) / 2)):
                    getattr(self, k)[-1] = v
            return False  # out-of-order rows are dropped (they are rare and need a sort)
        self.T.append(t); self.B.append(b); self.A.append(a); self.BQ.append(bq or 0)
        self.AQ.append(aq or 0); self.MK.append(mk); self.IX.append(ix); self.FR.append(fr)
        self.M.append((a + b) / 2)
        return True


class Dataset(object):
    def __init__(self, venue):
        self.venue = venue
        self.books = {}
        self.trades = {}          # sym -> sorted list of (t, p, q, side, key)
        self.ids = {}             # sym -> sorted unique contiguous-id list (may be empty)
        self.gap_records = collections.defaultdict(list)
        self.legacy_flags = collections.Counter()
        self.dupes = collections.Counter()
        self.unordered_book_rows = 0
        self.sources = []

    def summary_span(self):
        ts = [x[0] for xs in self.trades.values() for x in (xs[0], xs[-1])] if self.trades else []
        return (min(ts), max(ts)) if ts else (None, None)


def _valid(b, a):
    return b is not None and a is not None and b > 0 and a > b


def _finish_trades(ds, raw):
    """raw: sym -> list of dicts/tuples. Dedupe, sort, collect ids."""
    for s, rows in raw.items():
        seen_id, seen_uid, seen_tup = set(), set(), set()
        out, ids = [], []
        for t, p, q, side, tid, uid, to in rows:
            if tid is not None:
                if tid in seen_id:
                    ds.dupes[s] += 1
                    continue
                seen_id.add(tid)
                ids.append(tid)
            elif uid is not None:
                if uid in seen_uid:
                    ds.dupes[s] += 1
                    continue
                seen_uid.add(uid)
            else:
                k = (t, p, q, side)
                if k in seen_tup:
                    ds.dupes[s] += 1
                    continue
                seen_tup.add(k)
            if uid is not None:
                seen_uid.add(uid)
            key = ("to", to) if to else ("ts", t, side)
            out.append((t, p, q, side, key))
        out.sort(key=lambda x: (x[0], x[1], x[2], x[3]))
        ds.trades[s] = out
        ds.ids[s] = sorted(ids)


def load_unified(path, until=None, symbols=None):
    """path: a <out>/<venue> directory (or <out> containing exactly one venue directory)."""
    if not glob.glob(os.path.join(path, "book-*.ndjson.gz")) and not glob.glob(os.path.join(path, "trades-*.ndjson.gz")):
        subs = [d for d in sorted(os.listdir(path)) if os.path.isdir(os.path.join(path, d))]
        if len(subs) == 1:
            path = os.path.join(path, subs[0])
    ds = Dataset(os.path.basename(os.path.normpath(path)))
    ds.sources.append(path)
    rows = []
    for f in sorted(glob.glob(os.path.join(path, "book-*.ndjson.gz"))):
        for r in iter_ndjson_gz(f):
            if until and r.get("lt", 0) > until:
                continue
            if symbols and r["s"] not in symbols:
                continue
            if _valid(r.get("b"), r.get("a")):
                rows.append(r)
    rows.sort(key=lambda r: r["t"])
    for r in rows:
        bk = ds.books.setdefault(r["s"], Book())
        bk.add(r["t"], r["b"], r["a"], r.get("bq"), r.get("aq"), r.get("m"), r.get("i"), r.get("f"))
    raw = collections.defaultdict(list)
    extra_ids = collections.defaultdict(set)
    for f in sorted(glob.glob(os.path.join(path, "trades-*.ndjson.gz"))):
        for r in iter_ndjson_gz(f):
            if until and r.get("lt", 0) > until:
                continue
            if symbols and r["s"] not in symbols:
                continue
            if r.get("k"):  # liquidation / assignment / ...: not an ordinary taker fill, but its
                if r.get("id") is not None:  # id still counts for the continuity check
                    extra_ids[r["s"]].add(r["id"])
                continue
            if not r.get("p") or not r.get("q") or r.get("side") not in ("buy", "sell"):
                continue
            raw[r["s"]].append((r["t"], r["p"], r["q"], r["side"], r.get("id"), r.get("uid"), r.get("to")))
    _finish_trades(ds, raw)
    for s_, xs in extra_ids.items():
        ds.ids[s_] = sorted(set(ds.ids.get(s_, [])) | xs)
    for f in sorted(glob.glob(os.path.join(path, "gaps-*.ndjson.gz"))):
        for r in iter_ndjson_gz(f):
            if until and r.get("lt", 0) > until:
                continue
            ds.gap_records[r["s"]].append(r)
    return ds


def load_legacy_kraken(path, until=None, symbols=None, ref_symbols=("PF_XBTUSD",)):
    """Read-only reader for the old kraken-census format.

    tickers line: {"t": local, "srv": ISO serverTime, "r": [[symbol, bid, ask, bidSize, askSize,
      last, lastTime, lastSize, markPrice, indexPrice, volumeQuote, fundingRate, suspended, postOnly]]}
    trades line:  {"t": local, "s": symbol, "gap": bool, "tr": [[ISO time, price, size, side, type]]}
    Old trades carry no exchange id, so id continuity cannot be checked; the old collector's
    ``gap`` flag (a poll in which all 100 returned trades were new) is reported instead.
    Only ``fill`` trades are kept and exact duplicate tuples are dropped (as the study did).
    """
    ds = Dataset("kraken-legacy")
    ds.sources.append(path)
    raw = collections.defaultdict(list)
    for f in sorted(glob.glob(os.path.join(path, "trades-*.ndjson.gz"))):
        for d in iter_ndjson_gz(f):
            if until and d["t"] > until:
                continue
            s = d["s"]
            if symbols and s not in symbols:
                continue
            if d.get("gap"):
                ds.legacy_flags[s] += 1
                ds.gap_records[s].append({"s": s, "lt": d["t"], "missing": None,
                                          "why": "legacy: all 100 trades of a poll were new"})
            for t, p, q, side, typ in d["tr"]:
                if typ == "fill" and p and q:
                    raw[s].append((iso_to_epoch(t), p, q, side, None, None, None))
    _finish_trades(ds, raw)
    need = set(ds.trades) | set(ref_symbols or ())
    for f in sorted(glob.glob(os.path.join(path, "tickers-*.ndjson.gz"))):
        for d in iter_ndjson_gz(f):
            if until and d["t"] > until:
                continue
            srv = iso_to_epoch(d["srv"]) if d.get("srv") else d["t"]
            for r in d["r"]:
                if r[0] not in need:
                    continue
                if not _valid(r[1], r[2]) or r[12]:
                    continue
                bk = ds.books.setdefault(r[0], Book())
                if not bk.add(srv, r[1], r[2], r[3], r[4], r[8], r[9], r[11]) and srv < bk.T[-1]:
                    ds.unordered_book_rows += 1
    return ds

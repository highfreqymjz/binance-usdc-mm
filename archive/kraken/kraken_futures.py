"""Kraken Futures public-market-data adapter (REST polling, no account, no keys).

Endpoints (all public, futures.kraken.com):
  GET /derivatives/api/v3/instruments                 instrument metadata (saved once)
  GET /derivatives/api/v3/tickers                     all tickers: bid/ask/sizes/mark/index/funding
  GET /derivatives/api/v3/history?symbol=S            the 100 most recent trades, each with a
      per-market ``sequence_id`` (contiguous across trades; order may be permuted between
      trades with equal timestamps) -> used as the trade id for gap detection.
  GET /api/history/v3/market/S/executions?since=&before=&sort=asc&count=
      execution history with taker-order ids and a continuationToken; used only to
      BACKFILL when a /history poll shows a sequence hole. Backfilled trades carry no
      sequence_id (id=None, src="exec"), so analyze.py still lists the hole and how many
      trades were backfilled into it.

The old census polled /history every 40 s per symbol regardless of activity, so busy
contracts overflowed the 100-trade window (research problem #3). Here every symbol's poll
interval adapts to its observed trade rate (aim: <= ``target_fill`` of the window per poll),
and holes trigger the backfill above.
"""
import time
import urllib.parse

from venues.base import Poller
from venues.common import fnum, iso_to_epoch

BASE = "https://futures.kraken.com"
WINDOW = 100


def perpetuals_by_volume(tickers):
    rows = [x for x in tickers.get("tickers", [])
            if x.get("tag") == "perpetual" and not x.get("suspended")]
    rows.sort(key=lambda x: -(x.get("volumeQuote") or 0))
    return [x["symbol"] for x in rows]


def parse_tickers(d, wanted, lt):
    t = iso_to_epoch(d["serverTime"]) if d.get("serverTime") else lt
    out = []
    for x in d.get("tickers", []):
        s = x.get("symbol")
        if s not in wanted or x.get("suspended"):
            continue
        f = x.get("relativeFundingRate")
        if f is None:
            f = x.get("fundingRate")
        out.append({"s": s, "t": t, "lt": lt, "b": x.get("bid"), "a": x.get("ask"),
                    "bq": x.get("bidSize"), "aq": x.get("askSize"), "m": x.get("markPrice"),
                    "i": x.get("indexPrice"), "f": f})
    return out


def parse_history(sym, d, lt):
    out = []
    for x in d.get("history", []):
        if x.get("price") is None or x.get("size") is None:
            continue
        r = {"s": sym, "t": iso_to_epoch(x["time"]), "lt": lt, "p": float(x["price"]),
             "q": float(x["size"]), "side": x.get("side"),
             "id": int(x["sequence_id"]) if x.get("sequence_id") is not None else None,
             "uid": x.get("uid"), "src": "history"}
        if x.get("type") and x["type"] != "fill":
            r["k"] = x["type"]
        out.append(r)
    return out


def parse_executions(sym, d, lt):
    out = []
    for el in d.get("elements", []):
        ex = el.get("event", {}).get("Execution", {}).get("execution")
        if not ex:
            continue
        tk = ex.get("takerOrder") or {}
        side = (tk.get("direction") or "").lower()
        out.append({"s": sym, "t": ex["timestamp"] / 1000.0, "lt": lt, "p": fnum(ex.get("price")),
                    "q": fnum(ex.get("quantity")), "side": side, "id": None, "uid": ex.get("uid"),
                    "to": tk.get("uid"), "src": "exec"})
    return out


class KrakenFutures(Poller):
    name = "kraken"

    def __init__(self, fetch, writer, state, stopper, clock=time.time, log=print,
                 book_interval=5.0, max_rps=2.0, target_fill=0.4, backfill=True, base=BASE):
        Poller.__init__(self, fetch, writer, state, stopper, clock, log, book_interval)
        self.base = base
        self.min_gap = 1.0 / float(max_rps)
        self.target_fill = target_fill
        self.do_backfill = backfill
        self.last_req = 0.0
        self.rate = {}           # symbol -> EWMA trades/s
        self.last_poll = {}
        self.seen = {}           # symbol -> recent uids (dedupe between /history and backfill)
        self.state.data.setdefault("last_id", {})
        self.state.data.setdefault("last_t", {})

    def request(self, path, params=None, max_tries=30):
        url = self.base + path + ("?" + urllib.parse.urlencode(params) if params else "")
        for _ in range(max_tries):
            if self.stopper.stopped:
                return None
            wait = self.last_req + self.min_gap - self.clock()
            if wait > 0:
                self.stopper.sleep(wait)
            self.last_req = self.clock()
            self.stats["requests"] += 1
            try:
                r = self.fetch(url)
            except Exception as e:
                self.stats["errors"] += 1
                d = self.backoff.delay_for(0)
                self.log("[kraken] %s network error %r; retry in %.0fs" % (path, str(e)[:120], d))
                self.stopper.sleep(d)
                continue
            if r.status == 200:
                try:
                    j = r.json()
                except ValueError:
                    j = None
                if isinstance(j, dict) and j.get("result") == "error":
                    self.stats["errors"] += 1
                    d = self.backoff.delay_for(0)
                    self.log("[kraken] %s API error %s; retry in %.0fs" % (path, j.get("error"), d))
                    self.stopper.sleep(d)
                    continue
                self.backoff.ok()
                return j
            if r.status in (429, 418, 403, 408) or r.status >= 500:
                self.stats["throttled" if r.status in (418, 429) else "errors"] += 1
                d = self.backoff.delay_for(r.status, r.headers)
                self.log("[kraken] %s HTTP %d; backing off %.0fs" % (path, r.status, d))
                self.stopper.sleep(d)
                continue
            raise RuntimeError("Kraken %s HTTP %d: %s" % (path, r.status, r.body[:300]))
        raise RuntimeError("Kraken %s: giving up" % path)

    def discover_symbols(self, top=40):
        ins = self.request("/derivatives/api/v3/instruments")
        if ins is not None:
            self.writer.write_json("instruments-%d.json" % int(self.clock()), ins)
        tk = self.request("/derivatives/api/v3/tickers")
        return perpetuals_by_volume(tk or {})[:top]

    def poll_book(self):
        lt = self.clock()
        d = self.request("/derivatives/api/v3/tickers")
        if d is None:
            return
        recs = parse_tickers(d, set(self.symbols), lt)
        self.writer.write_many("book", recs)
        self.stats["book_rows"] += len(recs)

    def poll_trades(self, sym):
        d = self.request("/derivatives/api/v3/history", {"symbol": sym})
        if d is None:
            return 0, False
        lt = self.clock()
        recs = parse_history(sym, d, lt)
        seen = self.seen.setdefault(sym, set())
        last = self.state.data["last_id"].get(sym)
        # dedupe by uid; right after a restart (empty uid cache) fall back to the saved id
        new = [r for r in recs if r["uid"] not in seen and
               (seen or last is None or r["id"] is None or r["id"] > last)]
        gaps = []
        ids = sorted(r["id"] for r in new if r["id"] is not None)
        if last is not None and ids and ids[0] > last + 1:
            lo = max([r["t"] for r in recs if r["id"] is not None and r["id"] <= last] or
                     [self.state.data["last_t"].get(sym) or (min(r["t"] for r in new) - 60)])
            hi = min(r["t"] for r in new)
            g = {"s": sym, "lt": lt, "from_id": last + 1, "to_id": ids[0], "missing": ids[0] - last - 1,
                 "t0": lo, "t1": hi, "why": "sequence_id jump between /history polls"}
            if self.do_backfill:
                bf = self.backfill(sym, lo, hi, seen | set(r["uid"] for r in new))
                g["backfilled"] = len(bf)
                new = bf + new
                self.stats["backfilled"] += len(bf)
            gaps.append(g)
        # every returned trade is now either newly written or was written before (resume)
        for r in new + recs:
            if r.get("uid"):
                seen.add(r["uid"])
        if len(seen) > 20000:
            keep = set(r["uid"] for r in recs)
            seen.clear()
            seen.update(keep)
        if new:
            self.writer.write_many("trades", new)
        if gaps:
            self.writer.write_many("gaps", gaps)
            self.stats["gaps"] += len(gaps)
            self.stats["missing_ids"] += sum(g["missing"] for g in gaps)
        self.stats["trades"] += len(new)
        if ids:
            self.state.data["last_id"][sym] = max(ids[-1], last or ids[-1])
            self.state.data["last_t"][sym] = max(r["t"] for r in new)
        self.state.save()
        # trade-rate estimate for the adaptive interval
        prev = self.last_poll.get(sym)
        self.last_poll[sym] = lt
        if prev is not None and lt > prev:
            inst = len(new) / (lt - prev)
            self.rate[sym] = 0.7 * self.rate.get(sym, inst) + 0.3 * inst
        elif len(recs) >= 2:  # first poll: the 100-trade window itself gives a rate estimate
            span = max(r["t"] for r in recs) - min(r["t"] for r in recs)
            self.rate[sym] = (len(recs) - 1) / max(span, 1e-3)
        return len(new), bool(gaps)

    def backfill(self, sym, t0, t1, seen, max_pages=20):
        out = []
        params = {"since": int(t0 * 1000), "before": int(t1 * 1000) + 1, "sort": "asc", "count": 1000}
        for _ in range(max_pages):
            d = self.request("/api/history/v3/market/%s/executions" % sym, params)
            if d is None:
                break
            lt = self.clock()
            for r in parse_executions(sym, d, lt):
                if r["uid"] not in seen and t0 <= r["t"] <= t1:
                    out.append(r)
                    seen.add(r["uid"])
            tok = d.get("continuationToken")
            if not tok:
                break
            params = dict(params, continuationToken=tok)
        return out

    def trade_interval(self, sym):
        r = self.rate.get(sym)
        if not r:
            return 10.0
        return max(2.0, min(60.0, self.target_fill * WINDOW / r))

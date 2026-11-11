"""Binance USDⓈ-M futures public-market-data adapter (REST polling, no account, no keys).

NOT VERIFIED AGAINST THE LIVE API. Written from the official documentation and tested only
against the documentation's response examples (see tests/fixtures/binance/SOURCES.md).

Endpoints and request weights (USDⓈ-M Market Data REST API, developers.binance.com):
  GET /fapi/v1/exchangeInfo                weight 1
  GET /fapi/v1/ticker/bookTicker           weight 2 one symbol, 5 all symbols
      (doc note: X-MBX-USED-WEIGHT-1M on this endpoint is not accurate -> ignored here)
  GET /fapi/v1/premiumIndex                weight 1 one symbol, 10 all symbols
  GET /fapi/v1/aggTrades                   weight 20; fromId inclusive; limit <= 1000;
      only the past 48 hours can be queried; "Market trades that fill in 100ms with the
      same price and the same taking side will have the quantity aggregated".
REQUEST_WEIGHT limit comes from exchangeInfo.rateLimits (2400/min in the doc example).

Completeness: trades are paged by aggregate id with ``fromId = last_id + 1`` so nothing is
skipped as long as the collector is never more than ~48 h behind; any hole in the
aggregate-id sequence is written to gaps-*.ndjson.gz and counted by analyze.py.
HTTP 451 (restricted location) raises VenueBlocked and the collector exits.
"""
import time
import urllib.parse

from .base import Poller
from .common import VenueBlocked, fnum

BASE = "https://fapi.binance.com"
DOC_URL = ("https://developers.binance.com/docs/derivatives/usds-margined-futures/"
           "market-data/rest-api")
W_EXCHANGE_INFO = 1
W_BOOK_ONE, W_BOOK_ALL = 2, 5
W_PREM_ONE, W_PREM_ALL = 1, 10
W_AGG = 20
AGG_LIMIT = 1000
RETENTION_S = 48 * 3600
BLOCKED_MSG = ("HTTP 451 from Binance: service unavailable from a restricted location. "
               "This machine's IP is in a jurisdiction Binance does not serve. "
               "Run the collector from an eligible location; do NOT use a proxy/VPN to evade it.")


def usdc_perpetuals(exchange_info):
    """Symbols that are USDC-quoted perpetuals currently TRADING, sorted."""
    out = []
    for s in exchange_info.get("symbols", []):
        if (s.get("contractType") == "PERPETUAL" and s.get("quoteAsset") == "USDC"
                and s.get("status") == "TRADING"):
            out.append(s["symbol"])
    return sorted(out)


def weight_limit(exchange_info, default=2400):
    for r in exchange_info.get("rateLimits", []):
        if (r.get("rateLimitType") == "REQUEST_WEIGHT" and r.get("interval") == "MINUTE"
                and int(r.get("intervalNum", 1)) == 1):
            return int(r["limit"])
    return default


def _as_list(x):
    return x if isinstance(x, list) else [x]


def parse_book(book, prem, wanted, lt):
    """Join bookTicker and premiumIndex payloads (object or array) into book records."""
    pm = dict((p["symbol"], p) for p in _as_list(prem) if "symbol" in p)
    out = []
    for b in _as_list(book):
        s = b.get("symbol")
        if s not in wanted:
            continue
        bid, ask = fnum(b.get("bidPrice")), fnum(b.get("askPrice"))
        p = pm.get(s, {})
        # bookTicker.time is the time of the last book change (can be old for a quiet book);
        # premiumIndex.time is the server's current time, so it stamps the snapshot itself.
        t = p.get("time") or b.get("time")
        out.append({"s": s, "t": (t / 1000.0) if t else lt, "lt": lt, "bt": b.get("time"), "b": bid, "a": ask,
                    "bq": fnum(b.get("bidQty")), "aq": fnum(b.get("askQty")),
                    "m": fnum(p.get("markPrice")), "i": fnum(p.get("indexPrice")),
                    "f": fnum(p.get("lastFundingRate"))})
    return out


def parse_aggtrades(sym, rows, lt):
    """aggTrades rows -> trade records. m=true means the buyer was the maker -> taker SELL."""
    out = []
    for r in rows:
        out.append({"s": sym, "t": r["T"] / 1000.0, "lt": lt, "p": float(r["p"]), "q": float(r["q"]),
                    "side": "sell" if r["m"] else "buy", "id": int(r["a"]),
                    "fi": int(r["f"]), "li": int(r["l"]), "src": "aggTrades"})
    return out


def contiguous(sym, last_id, records, lt):
    """Drop already-seen ids and emit gap records for holes. Returns (new, gaps, last_id)."""
    new, gaps = [], []
    exp = None if last_id is None else last_id + 1
    prev_t = None
    for r in sorted(records, key=lambda x: x["id"]):
        if exp is not None and r["id"] < exp:
            continue  # duplicate (overlapping page / resume)
        if exp is not None and r["id"] > exp:
            gaps.append({"s": sym, "lt": lt, "from_id": exp, "to_id": r["id"], "missing": r["id"] - exp,
                         "t0": prev_t, "t1": r["t"], "why": "aggTrade id jump"})
        new.append(r)
        exp = r["id"] + 1
        prev_t = r["t"]
    return new, gaps, (exp - 1 if exp is not None else last_id)


class WeightGovernor(object):
    """Keeps request weight per UTC minute under ``budget`` (fraction of the venue limit).

    Counts weight locally and also reads X-MBX-USED-WEIGHT-1M (which includes weight used
    by anything else on the same IP); whichever is higher is used. If the header says the
    IP is above the budget, waits for the next minute window.
    """

    def __init__(self, limit=2400, frac=0.5, clock=time.time, sleep=time.sleep):
        self.limit = int(limit)
        self.frac = float(frac)
        self.clock = clock
        self.sleep = sleep
        self.minute = None
        self.spent = 0
        self.hdr = 0
        self.waited = 0.0

    @property
    def budget(self):
        return max(1, int(self.limit * self.frac))

    def _roll(self):
        m = int(self.clock() // 60)
        if m != self.minute:
            self.minute, self.spent, self.hdr = m, 0, 0
        return m

    def acquire(self, w):
        while True:
            m = self._roll()
            if max(self.spent, self.hdr) + w <= self.budget or (self.spent == 0 and self.hdr == 0):
                self.spent += w
                return
            d = (m + 1) * 60 - self.clock() + 0.5
            self.waited += d
            self.sleep(d)

    def observe(self, headers, trust_header=True):
        if not trust_header:
            return
        v = headers.get("x-mbx-used-weight-1m")
        if v is None:
            return
        try:
            used = int(v)
        except ValueError:
            return
        self._roll()
        self.hdr = max(self.hdr, used)


class BinanceUsdm(Poller):
    name = "binance"

    def __init__(self, fetch, writer, state, stopper, clock=time.time, log=print,
                 book_interval=5.0, weight_frac=0.5, base=BASE):
        Poller.__init__(self, fetch, writer, state, stopper, clock, log, book_interval)
        self.base = base
        self.gov = WeightGovernor(2400, weight_frac, clock, stopper.sleep)
        self.state.data.setdefault("last_id", {})
        self.state.data.setdefault("last_t", {})

    # ---- HTTP ------------------------------------------------------------------
    def request(self, path, params, weight, trust_header=True, max_tries=50):
        url = self.base + path + ("?" + urllib.parse.urlencode(params) if params else "")
        for _ in range(max_tries):
            if self.stopper.stopped:
                return None
            self.gov.acquire(weight)
            self.stats["requests"] += 1
            try:
                r = self.fetch(url)
            except Exception as e:  # network error / timeout
                self.stats["errors"] += 1
                d = self.backoff.delay_for(0)
                self.log("[binance] %s network error %r; retry in %.0fs" % (path, str(e)[:120], d))
                self.stopper.sleep(d)
                continue
            self.gov.observe(r.headers, trust_header)
            if r.status == 200:
                self.backoff.ok()
                return r.json()
            if r.status == 451:
                raise VenueBlocked(BLOCKED_MSG)
            if r.status in (418, 429, 403, 408) or r.status >= 500:
                if r.status in (418, 429):
                    self.stats["throttled"] += 1
                else:
                    self.stats["errors"] += 1
                d = self.backoff.delay_for(r.status, r.headers)
                self.log("[binance] %s HTTP %d; backing off %.0fs" % (path, r.status, d))
                self.stopper.sleep(d)
                continue
            raise RuntimeError("Binance %s HTTP %d: %s" % (path, r.status, r.body[:300]))
        raise RuntimeError("Binance %s: giving up after %d tries" % (path, max_tries))

    # ---- discovery -------------------------------------------------------------
    def discover_symbols(self):
        info = self.request("/fapi/v1/exchangeInfo", None, W_EXCHANGE_INFO)
        self.gov.limit = weight_limit(info, self.gov.limit)
        self.writer.write_json("exchangeInfo-%d.json" % int(self.clock()), info)
        return usdc_perpetuals(info)

    # ---- polls -----------------------------------------------------------------
    def _book_weight_all(self):
        return W_BOOK_ALL + W_PREM_ALL

    def _per_symbol_book(self):
        return len(self.symbols) * (W_BOOK_ONE + W_PREM_ONE) < self._book_weight_all()

    def poll_book(self):
        lt = self.clock()
        wanted = set(self.symbols)
        if self._per_symbol_book():
            book, prem = [], []
            for s in self.symbols:
                b = self.request("/fapi/v1/ticker/bookTicker", {"symbol": s}, W_BOOK_ONE, trust_header=False)
                p = self.request("/fapi/v1/premiumIndex", {"symbol": s}, W_PREM_ONE)
                if b is None or p is None:
                    return
                book.append(b)
                prem.append(p)
        else:
            book = self.request("/fapi/v1/ticker/bookTicker", None, W_BOOK_ALL, trust_header=False)
            prem = self.request("/fapi/v1/premiumIndex", None, W_PREM_ALL)
            if book is None or prem is None:
                return
        recs = parse_book(book, prem, wanted, lt)
        self.writer.write_many("book", recs)
        self.stats["book_rows"] += len(recs)

    def poll_trades(self, sym):
        last = self.state.data["last_id"].get(sym)
        last_t = self.state.data["last_t"].get(sym)
        now = self.clock()
        gaps = []
        if last is not None and last_t is not None and now - last_t > RETENTION_S - 3600:
            gaps.append({"s": sym, "lt": now, "from_id": last + 1, "to_id": None, "missing": None,
                         "t0": last_t, "t1": None, "why": "resume beyond aggTrades 48h retention"})
            last = None
        if last is None:
            rows = self.request("/fapi/v1/aggTrades", {"symbol": sym, "limit": 1}, W_AGG)
            if rows is None:
                return 0, False
            if not rows:
                self._write(sym, [], gaps, None, None)
                return 0, False
            last = int(rows[-1]["a"]) - 1  # start at the latest trade, inclusive
        rows = self.request("/fapi/v1/aggTrades", {"symbol": sym, "fromId": last + 1, "limit": AGG_LIMIT}, W_AGG)
        if rows is None:
            return 0, False
        lt = self.clock()
        new, g2, last2 = contiguous(sym, last, parse_aggtrades(sym, rows, lt), lt)
        gaps += g2
        self._write(sym, new, gaps, last2, new[-1]["t"] if new else last_t)
        return len(new), len(rows) >= AGG_LIMIT

    def _write(self, sym, new, gaps, last_id, last_t):
        if new:
            self.writer.write_many("trades", new)
        if gaps:
            self.writer.write_many("gaps", gaps)
            self.stats["gaps"] += len(gaps)
            self.stats["missing_ids"] += sum(g["missing"] or 0 for g in gaps)
        self.stats["trades"] += len(new)
        if last_id is not None:
            self.state.data["last_id"][sym] = last_id
            self.state.data["last_t"][sym] = last_t if last_t is not None else self.clock()
        self.state.save()

    def trade_interval(self, sym):
        """Spread the weight left after book polling evenly over symbols."""
        book_w = 0.0
        if self.book_interval > 0:
            per = (len(self.symbols) * (W_BOOK_ONE + W_PREM_ONE) if self._per_symbol_book()
                   else self._book_weight_all())
            book_w = per * 60.0 / self.book_interval
        calls = max(1.0, (self.gov.budget - book_w) / W_AGG)
        return max(2.0, len(self.symbols) * 60.0 / calls)

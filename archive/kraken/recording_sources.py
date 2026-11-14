"""Frozen source adapters for offline recordings and protocol regression fixtures."""
import json
from decimal import Decimal

from l2book import KrakenSpotBook
from record_l2 import Source

KF_URL = "wss://futures.kraken.com/ws/v1"
CB_URL = "wss://ws-feed.exchange.coinbase.com"
KS_URL = "wss://ws.kraken.com/v2"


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
            dmsg = json.loads(raw, parse_float=Decimal)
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

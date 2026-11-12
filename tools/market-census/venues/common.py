"""Shared plumbing for the venue adapters: HTTP, backoff, hourly gz ndjson writer, state file.

Standard library only (Python 3.9+). Every adapter receives a ``fetch`` callable so the
network can be replaced by offline fixtures in tests; production code uses ``urllib_fetch``.

Unified on-disk format (one JSON object per line, gzip, one file per UTC hour of local
receive time) under ``<out>/<venue>/``:

  book-YYYYMMDD-HH.ndjson.gz    {"s","t","lt","b","a","bq","aq","m","i","f"}
      s symbol, t exchange timestamp of the snapshot (epoch s; Kraken serverTime, Binance
      premiumIndex.time), lt local receive time (epoch s), optional bt Binance bookTicker.time,
      b/a best bid/ask, bq/aq sizes at best (venue units), m mark, i index,
      f funding rate (fraction per funding period; None if unknown)
  trades-YYYYMMDD-HH.ndjson.gz  {"s","t","lt","p","q","side","id", optional "uid","to","k","src","fi","li"}
      side = TAKER side ("buy"/"sell"); id = exchange trade id that is contiguous per
      symbol (Kraken sequence_id, Binance aggTrade id) or None when the source has none;
      uid exchange uuid, to taker-order id, k trade kind if not a normal fill,
      src source endpoint tag, fi/li first/last raw trade id (Binance aggTrades).
  gaps-YYYYMMDD-HH.ndjson.gz    {"s","lt","from_id","to_id","missing","t0","t1","why", optional "backfilled"}
      a hole the collector itself detected (ids from_id..to_id exclusive never received).
"""
import gzip
import json
import os
import signal
import threading
import time
import urllib.error
import urllib.request

UA = "market-census/0.2 (public market data research; no account)"


class Response(object):
    def __init__(self, status, headers, body):
        self.status = int(status)
        self.headers = dict((k.lower(), v) for k, v in (headers or {}).items())
        self.body = body  # bytes

    def json(self):
        return json.loads(self.body.decode("utf-8"))


def urllib_fetch(url, timeout=15.0):
    """GET url and return Response for any HTTP status (never raises on 4xx/5xx)."""
    req = urllib.request.Request(url, headers={"User-Agent": UA, "Accept": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return Response(r.status, dict(r.headers.items()), r.read())
    except urllib.error.HTTPError as e:
        body = b""
        try:
            body = e.read()
        except Exception:
            pass
        return Response(e.code, dict(e.headers.items()) if e.headers else {}, body)


class VenueBlocked(Exception):
    """Fatal: the venue refuses service to this location/IP (e.g. HTTP 451). Do not retry."""


class Backoff(object):
    """Retry policy. ``delay_for`` returns seconds to wait after a failed response.

    * 418/429: honour Retry-After (seconds) when present; otherwise 429 -> 60 s and
      418 -> 120 s. Repeated consecutive throttles double the wait (cap 3 h), because
      Binance escalates bans for clients that do not back off.
    * 5xx / 408 / network error: exponential 1, 2, 4 ... capped at 60 s.
    * 403 (WAF): exponential starting at 30 s, capped at 15 min.
    """

    def __init__(self):
        self.throttle_streak = 0
        self.error_streak = 0

    def ok(self):
        self.throttle_streak = 0
        self.error_streak = 0

    def delay_for(self, status, headers=None):
        headers = dict((k.lower(), v) for k, v in (headers or {}).items())
        if status in (418, 429):
            ra = headers.get("retry-after")
            base = None
            if ra is not None:
                try:
                    base = max(1.0, float(ra))
                except ValueError:
                    base = None
            if base is None:
                base = 120.0 if status == 418 else 60.0
            d = min(base * (2 ** self.throttle_streak), 3 * 3600.0)
            self.throttle_streak += 1
            return d
        if status == 403:
            d = min(30.0 * (2 ** self.error_streak), 900.0)
            self.error_streak += 1
            return d
        d = min(1.0 * (2 ** self.error_streak), 60.0)
        self.error_streak += 1
        return d


class Stopper(object):
    """Graceful-exit flag set by SIGINT/SIGTERM; ``sleep`` wakes early when stopped."""

    def __init__(self, install=True):
        self.ev = threading.Event()
        if install:
            for sig in (signal.SIGINT, signal.SIGTERM):
                try:
                    signal.signal(sig, self._handler)
                except (ValueError, OSError):  # not main thread
                    pass

    def _handler(self, signum, frame):
        if self.ev.is_set():  # second Ctrl-C: hard exit
            raise KeyboardInterrupt
        print("\n[collect] signal %d: finishing current batch and exiting" % signum, flush=True)
        self.ev.set()

    @property
    def stopped(self):
        return self.ev.is_set()

    def stop(self):
        self.ev.set()

    def sleep(self, s):
        if s > 0:
            self.ev.wait(s)


class HourlyWriter(object):
    """Append records to <out>/<venue>/<kind>-YYYYMMDD-HH.ndjson.gz (UTC hour of ``lt``).

    Each ``write_many`` call opens, appends one gzip member and closes, so a crash can at
    worst truncate the final member; readers tolerate that (see ``iter_ndjson_gz``).
    """

    def __init__(self, out, venue):
        self.dir = os.path.join(out, venue)
        os.makedirs(self.dir, exist_ok=True)
        self.bytes_written = 0

    def path(self, kind, lt):
        return os.path.join(self.dir, time.strftime(kind + "-%Y%m%d-%H.ndjson.gz", time.gmtime(lt)))

    def write_many(self, kind, records):
        groups = {}
        for r in records:
            groups.setdefault(self.path(kind, r["lt"]), []).append(r)
        for p, rs in groups.items():
            data = "".join(json.dumps(r, separators=(",", ":")) + "\n" for r in rs)
            before = os.path.getsize(p) if os.path.exists(p) else 0
            with gzip.open(p, "at") as f:
                f.write(data)
            self.bytes_written += os.path.getsize(p) - before

    def write_json(self, name, obj):
        with open(os.path.join(self.dir, name), "w") as f:
            json.dump(obj, f)


def iter_ndjson_gz(path):
    """Yield parsed lines; tolerate a truncated last gzip member or a bad line."""
    try:
        with gzip.open(path, "rt") as f:
            for line in f:
                try:
                    yield json.loads(line)
                except ValueError:
                    continue
    except (EOFError, OSError):
        return


class State(object):
    """Small JSON state file (atomic replace) used for resume."""

    def __init__(self, path):
        self.path = path
        self.data = {}
        if os.path.exists(path):
            try:
                with open(path) as f:
                    self.data = json.load(f)
            except ValueError:
                self.data = {}

    def save(self):
        tmp = self.path + ".tmp"
        with open(tmp, "w") as f:
            json.dump(self.data, f)
        os.replace(tmp, self.path)


def fnum(x):
    """float or None (Binance sends decimals as strings)."""
    if x is None or x == "":
        return None
    try:
        return float(x)
    except (TypeError, ValueError):
        return None


def iso_to_epoch(s):
    """'2026-11-11T21:08:04.855363239Z' -> epoch seconds (float), nanosecond-safe."""
    import calendar
    s = s.rstrip("Z")
    frac = 0.0
    if "." in s:
        s, f = s.split(".", 1)
        frac = float("0." + (f or "0"))
    return calendar.timegm((int(s[0:4]), int(s[5:7]), int(s[8:10]), int(s[11:13]),
                            int(s[14:16]), int(s[17:19]), 0, 0, 0)) + frac

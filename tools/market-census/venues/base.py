"""Polling scheduler shared by both adapters.

One loop, one request at a time: the book snapshot is due every ``book_interval`` seconds
and has priority; otherwise the trade poll with the earliest due time runs. Adapters
implement ``poll_book()``, ``poll_trades(sym) -> (n_new, more_pending)`` and
``trade_interval(sym)``.
"""
import time

from .common import Backoff, State, VenueBlocked  # noqa: F401  (re-exported for adapters)


class Poller(object):
    name = "base"

    def __init__(self, fetch, writer, state, stopper, clock=time.time, log=print,
                 book_interval=5.0):
        self.fetch = fetch
        self.writer = writer
        self.state = state
        self.stopper = stopper
        self.clock = clock
        self.log = log
        self.book_interval = float(book_interval)
        self.backoff = Backoff()
        self.symbols = []
        self.stats = {"requests": 0, "book_rows": 0, "trades": 0, "gaps": 0, "missing_ids": 0,
                      "backfilled": 0, "throttled": 0, "errors": 0}

    # ---- hooks -----------------------------------------------------------------
    def poll_book(self):
        raise NotImplementedError

    def poll_trades(self, sym):
        raise NotImplementedError

    def trade_interval(self, sym):
        return 10.0

    # ---- loop ------------------------------------------------------------------
    def run(self, symbols, end_time, progress_every=600.0, on_progress=None):
        self.symbols = list(symbols)
        now = self.clock()
        next_book = now
        due = dict((s, now) for s in self.symbols)
        next_progress = now + progress_every
        while not self.stopper.stopped and self.clock() < end_time:
            now = self.clock()
            if now >= next_progress and on_progress:
                on_progress(self)
                next_progress = now + progress_every
            if self.book_interval > 0 and now >= next_book:
                self.poll_book()
                next_book = max(next_book + self.book_interval, self.clock())
                continue
            if self.symbols:
                s = min(self.symbols, key=lambda x: due[x])
                if due[s] <= now:
                    n_new, more = self.poll_trades(s)
                    due[s] = self.clock() if more else self.clock() + self.trade_interval(s)
                    continue
                wake = min(due[s], next_book) if self.book_interval > 0 else due[s]
            else:
                wake = next_book
            self.stopper.sleep(min(max(0.0, wake - now), max(0.0, end_time - now), 1.0))
        if on_progress:
            on_progress(self)

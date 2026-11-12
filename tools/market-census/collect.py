#!/usr/bin/env python3
"""Public market-data census collector (read-only REST; no account, no keys, no orders).

  python3 collect.py --venue kraken  --hours 72 --out data
  python3 collect.py --venue binance --hours 120 --out data            # USDC perpetuals
  python3 collect.py --venue binance --symbols BTCUSDC,ETHUSDC --hours 1 --out data
  python3 collect.py --venue binance --estimate-only --symbols-count 30 --hours 120

Output: <out>/<venue>/{book,trades,gaps}-YYYYMMDD-HH.ndjson.gz (format: venues/common.py).
Resume: rerun the same command with the same --out; per-symbol trade cursors live in
<out>/<venue>/state.json. --hours counts from the start of each run.
Exit: Ctrl-C / SIGTERM finishes the current request, saves state and exits (second Ctrl-C
aborts). Exit code 3 = venue refused service to this location (HTTP 451).
"""
import argparse
import os
import shutil
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

from venues.common import HourlyWriter, State, Stopper, VenueBlocked, urllib_fetch  # noqa: E402
from venues import binance_usdm, kraken_futures  # noqa: E402

# Rough gzip bytes per record, measured on Kraken data (book ~ 55 B, trade ~ 40 B after gzip; 2026-11-11 smoke).
GZ_BYTES_BOOK = 55.0
GZ_BYTES_TRADE = 40.0


def estimate_bytes(n_symbols, hours, book_interval, trades_per_symbol_hour):
    book = n_symbols * hours * 3600.0 / book_interval * GZ_BYTES_BOOK if book_interval > 0 else 0
    tr = n_symbols * hours * trades_per_symbol_hour * GZ_BYTES_TRADE
    return book + tr


def human(n):
    for u in ("B", "KB", "MB", "GB", "TB"):
        if n < 1024 or u == "TB":
            return "%.1f %s" % (n, u)
        n /= 1024.0


def dir_size(d):
    tot = 0
    for root, _, files in os.walk(d):
        for f in files:
            try:
                tot += os.path.getsize(os.path.join(root, f))
            except OSError:
                pass
    return tot


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--venue", required=True, choices=["kraken", "binance"])
    ap.add_argument("--symbols", default="auto",
                    help="comma list, or 'auto' (binance: all USDC-quoted TRADING perpetuals from "
                         "exchangeInfo; kraken: top --top perpetuals by 24h quote volume)")
    ap.add_argument("--top", type=int, default=40, help="kraken auto: number of perpetuals")
    ap.add_argument("--hours", type=float, default=24.0)
    ap.add_argument("--out", default=os.path.join(HERE, "data"))
    ap.add_argument("--book-interval", type=float, default=5.0, help="seconds between book snapshots")
    ap.add_argument("--weight-frac", type=float, default=0.5,
                    help="binance: fraction of the REQUEST_WEIGHT/min limit this process may use")
    ap.add_argument("--max-rps", type=float, default=2.0, help="kraken: max requests per second")
    ap.add_argument("--no-backfill", action="store_true", help="kraken: do not backfill holes")
    ap.add_argument("--min-free-gb", type=float, default=2.0, help="stop when free disk falls below")
    ap.add_argument("--trades-per-hour", type=float, default=None,
                    help="estimate: trades per symbol per hour (default binance 3000, kraken 600)")
    ap.add_argument("--symbols-count", type=int, default=None, help="estimate-only: number of symbols")
    ap.add_argument("--estimate-only", action="store_true", help="print the disk estimate and exit (no network)")
    a = ap.parse_args(argv)

    tph = a.trades_per_hour or (3000.0 if a.venue == "binance" else 600.0)
    if a.estimate_only:
        n = a.symbols_count or (len(a.symbols.split(",")) if a.symbols != "auto" else 40)
        b = estimate_bytes(n, a.hours, a.book_interval, tph)
        print("estimate: %d symbols x %.1f h, book every %.1fs, ~%.0f trades/symbol/h -> ~%s "
              "(gzip; keep 2x headroom)" % (n, a.hours, a.book_interval, tph, human(b)))
        return 0

    os.makedirs(a.out, exist_ok=True)
    stopper = Stopper()
    writer = HourlyWriter(a.out, a.venue)
    state = State(os.path.join(writer.dir, "state.json"))
    log = lambda s: print(time.strftime("%Y-%m-%d %H:%M:%S ") + s, flush=True)  # noqa: E731
    if a.venue == "binance":
        ad = binance_usdm.BinanceUsdm(urllib_fetch, writer, state, stopper, log=log,
                                      book_interval=a.book_interval, weight_frac=a.weight_frac)
    else:
        ad = kraken_futures.KrakenFutures(urllib_fetch, writer, state, stopper, log=log,
                                          book_interval=a.book_interval, max_rps=a.max_rps,
                                          backfill=not a.no_backfill)
    try:
        if a.symbols == "auto":
            syms = ad.discover_symbols() if a.venue == "binance" else ad.discover_symbols(a.top)
        else:
            if a.venue == "binance":
                ad.discover_symbols()  # still reads the weight limit and saves exchangeInfo
            else:
                ad.discover_symbols(0)
            syms = [s.strip() for s in a.symbols.split(",") if s.strip()]
    except VenueBlocked as e:
        log("FATAL: " + str(e))
        return 3
    if not syms:
        log("no symbols selected; nothing to do")
        return 1
    prev = state.data.get("symbols")
    if prev and prev != syms:
        log("note: symbol list differs from the previous run in this --out (%d -> %d symbols)" % (len(prev), len(syms)))
    state.data["symbols"] = syms
    state.save()
    est = estimate_bytes(len(syms), a.hours, a.book_interval, tph)
    free = shutil.disk_usage(a.out).free
    log("%s: %d symbols, %.2f h -> %s; estimated disk ~%s (free %s)" % (
        a.venue, len(syms), a.hours, writer.dir, human(est), human(free)))
    if est * 2 > free - a.min_free_gb * 2 ** 30:
        log("WARNING: estimated size x2 exceeds free disk minus --min-free-gb; will stop early if needed")
    t_start = time.time()
    start_bytes = dir_size(writer.dir)

    def progress(p):
        el = max(1.0, time.time() - t_start)
        used = dir_size(writer.dir) - start_bytes
        rem_h = max(0.0, (t_start + a.hours * 3600 - time.time()) / 3600)
        log("progress: %s | %s written this run (%s/h, ~%s more to go) | free %s" % (
            " ".join("%s=%d" % kv for kv in sorted(p.stats.items())), human(used),
            human(used / el * 3600), human(used / el * 3600 * rem_h), human(shutil.disk_usage(a.out).free)))
        if shutil.disk_usage(a.out).free < a.min_free_gb * 2 ** 30:
            log("free disk below --min-free-gb; stopping")
            stopper.stop()

    try:
        ad.run(syms, t_start + a.hours * 3600, progress_every=600, on_progress=progress)
    except VenueBlocked as e:
        log("FATAL: " + str(e))
        state.save()
        return 3
    state.save()
    log("done.")
    return 0


if __name__ == "__main__":
    sys.exit(main())

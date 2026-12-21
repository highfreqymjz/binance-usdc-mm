"""Matched transaction-time event study. No labels are returned to the trader."""
import argparse
from bisect import bisect_left, bisect_right
from collections import defaultdict
from decimal import Decimal
import csv
import sys


def matched(lines, tick, horizons):
    if tick <= 0 or not horizons or min(horizons) < 0:
        raise ValueError("invalid tick or observation horizons")
    books = {}
    directions = defaultdict(set)
    for line in lines:
        _, stamp, kind, a, b, *_ = line.split()
        t = int(stamp)
        if kind == "b":
            bid, ask = Decimal(a), Decimal(b)
            if not 0 < bid < ask or bid % tick or ask % tick:
                raise ValueError("invalid or off-tick book")
            books[t] = (bid + ask) / (2 * tick)
        elif kind == "t" and a in ("0","1"):
            directions[t].add(1 if a == "0" else -1)
        else:
            raise ValueError("unrecognized record")
    times = sorted(books)
    if not times:
        raise ValueError("missing book")
    # One observation per unidirectional aggressor millisecond. Freeze a
    # strict left limit and never assume ordering of trades within that ms.
    for t, signs in sorted(directions.items()):
        i = bisect_left(times, t)
        if len(signs) != 1 or not i or t + max(horizons) > times[-1]:
            continue
        sign, = signs
        before = books[times[i-1]]
        moves = [sign * (books[times[bisect_right(times,t+h)-1]] - before)
                 for h in horizons]
        yield [t, "ask" if sign > 0 else "bid", t-times[i-1], *moves]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tick", type=Decimal)
    parser.add_argument("ms", type=int, nargs="+")
    args = parser.parse_args()
    writer = csv.writer(sys.stdout)
    writer.writerow(["transaction_ms","consumed_side","previous_quote_age_ms",
                     *(f"adverse_ticks_{h}ms" for h in args.ms)])
    writer.writerows(matched(sys.stdin, args.tick, args.ms))

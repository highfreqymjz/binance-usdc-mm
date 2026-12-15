"""Public opposite-side queue turnover, never a simulated fill or a quote.

For each holdout print at the strictly prior touch, observe the first
subsequent BBO. Count later public flow at the opposite price, strictly
before that side reprices. Overlapping windows cannot be added as volume.
"""
import bisect
from collections import Counter, defaultdict
from datetime import datetime, timezone
import json
from pathlib import Path
import sys

from touch_audit import SHA, book, rows, units


def audit(root, day):
    noon = int(datetime.fromisoformat(day).replace(tzinfo=timezone.utc, hour=12).timestamp()) * 1000
    prints = []
    flows = defaultdict(lambda: ([], [0]))
    for _, price, size, _, _, stamp, flag in rows(root, "aggTrades", day):
        t = int(stamp)
        if t < noon:
            continue
        if flag not in ("true", "false") or prints and t < prints[-1][0]:
            raise ValueError("unordered or invalid print")
        side = int(flag == "false")
        price = units(price, 1000)
        times, sums = flows[side, price]
        sums.append(sums[-1] + units(size, 100))
        times.append(t)
        prints.append((t, side, price))
    history = list(book(root, day))
    ready = [max(b[:2]) for b in history]
    exchange = [b[0] for b in history]
    result = Counter()
    # Reverse cursor for the first strictly different price. The last
    # open price run is censored, including if the file simply ends.
    for side in (0, 1):
        other = 1-side
        j = 2+other
        ends = [None]*len(history)
        for i in range(len(history)-2, -1, -1):
            ends[i] = exchange[i+1] if history[i][j] != history[i+1][j] else ends[i+1]
        for t, resting, price in prints:
            if side != resting:
                continue
            prior = bisect.bisect_left(ready, t) - 1
            if prior < 0 or history[prior][2+side] != price:
                continue
            i = bisect.bisect_right(exchange, t)
            if i == len(history) or ends[i] is None:
                result["censored"] += 1
                continue
            opposite = history[i][j]
            size = history[i][j+2]
            if size <= 0:
                raise ValueError("missing opposite quantity")
            times, sums = flows[other, opposite]
            left = bisect.bisect_right(times, ready[i])
            right = bisect.bisect_left(times, ends[i])
            q = sums[right] - sums[left] if left < right else 0
            result["observed"] += 1
            result["opposite_print"] += q > 0
            result["exceeds_display"] += q > size
            edge = (opposite-price)*(1-2*side)
            result["exceeds_and_positive_spread"] += q > size and edge > 0
    return result


if __name__ == "__main__":
    days = sorted({name[-14:-4] for name in SHA})
    print(json.dumps({day: audit(Path(sys.argv[1]), day) for day in days}, indent=2))

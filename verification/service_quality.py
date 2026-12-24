"""Join matured public forecasts to identifiable touch depletion, never own fills."""
import argparse
from bisect import bisect_left, bisect_right
from collections import defaultdict
import json
from math import fsum, isfinite


def sessions(records):
    current = []
    for record in records:
        if record is None:
            if current:
                yield current
            current = []
        else:
            current.append(record)
    if current:
        yield current


def observations(events, windows, tick, lot):
    """One label per (origin, horizon, resting side). Require strict watermarks."""
    if min(tick, lot) <= 0:
        raise ValueError("invalid contract units")
    books, prints, nodes, last = [], [], defaultdict(list), {}
    previous = None
    for event in events:
        now = event["receive_ns"]
        if previous is not None and now < previous:
            raise ValueError("regressed local receipt clock")
        previous = now
        kind = "book" if "book" in event else "trade"
        t, seq = event["transaction_ms"], event["sequence"]
        if t is None or (kind in last and (t < last[kind][0] or seq <= last[kind][1])):
            raise ValueError("missing time, duplicate or regressed native stream")
        last[kind] = t, seq
        if kind == "book":
            book = event["book"]
            if (not 0 < book["bid"] < book["ask"] or book["bid"] % tick or book["ask"] % tick
                    or min(book["bid_quantity"], book["ask_quantity"]) <= 0):
                raise ValueError("invalid touch")
            books.append(event)
        else:
            if event["trade"]["side"] not in (-1, 1):
                raise ValueError("invalid aggressor")
            prints.append(event)
            nodes[t].append(event)
    if not books or not prints:
        return
    btime = [b["transaction_ms"] for b in books]
    receive = [b["receive_ns"] for b in books]
    trade_time = [p["receive_ns"] for p in prints]
    for start, h, mid, raw, published, y in windows:
        end = start + h
        if start < receive[0] or end >= min(receive[-1], trade_time[-1]):
            continue
        anchor = books[bisect_right(receive, start)-1]["book"]
        terminal = books[bisect_right(receive, end)-1]["book"]
        mismatch = (anchor["bid"]+anchor["ask"] != 2*mid*tick or
                    terminal["bid"]+terminal["ask"] != 2*(mid+y)*tick)
        current = prints[bisect_right(trade_time, start):bisect_right(trade_time, end)]
        for sign, side in ((1, "bid"), (-1, "ask")):
            volume = 0
            reason = "unmatched_price_cut" if mismatch else None
            for event in current:
                trade = event["trade"]
                if trade["side"] != -sign or trade.get("normal_quantity") == 0:
                    continue
                t = event["transaction_ms"]
                i, j = bisect_left(btime, t), bisect_right(btime, t)
                qty = trade.get("normal_quantity")
                if (not i or i == j or j == len(books) or t >= last["trade"][0]
                        or len(nodes[t]) != 1 or qty is None or qty < 0 or qty % lot
                        or qty > trade["quantity"]):
                    reason = "unresolved_node"
                    break
                before, after = books[i-1]["book"], books[j-1]["book"]
                price = trade["price"]
                if price != before[side] or sign*(after[side]-price) > 0:
                    reason = "level_hidden"
                    break
                if books[j-1]["receive_ns"] > end or books[j-1]["receive_ns"] <= start:
                    reason = "outside_visible_window"
                    break
                key = side+"_quantity"
                remaining = after[key] if after[side] == price else 0
                if before[key] % lot or remaining % lot:
                    reason = "fractional_lot"
                    break
                volume += min(qty, max(0, before[key]-remaining)) // lot
            yield dict(origin_ns=start, horizon_ns=h, side=side, sign=sign,
                       mid=mid, raw=raw, published=published, change=y,
                       service_lots=volume if reason is None else None, censored=reason)


def summarize(rows):
    groups = defaultdict(list)
    for row in rows:
        groups[row["horizon_ns"], row["side"]].append(row)
    for (h, side), group in sorted(groups.items()):
        valid = [r for r in group if r["service_lots"] is not None]
        n = len(valid)
        volume = sum(r["service_lots"] for r in valid)
        vy = sum(r["service_lots"]*r["change"] for r in valid)
        y = sum(r["change"] for r in valid)
        sign = group[0]["sign"]
        def residual(model):
            return (sign*sum(r["service_lots"]*(r["change"]-r[model])
                             for r in valid)/volume if volume else None)
        yield dict(horizon_ns=h, side=side, windows=n, censored=len(group)-n,
                   mean_service=volume/n if n else None, mean_service_change=vy/n if n else None,
                   signed_covariance=sign*(vy/n-volume*y/n**2) if n else None,
                   raw_residual_ticks=residual("raw"), published_residual_ticks=residual("published"))


def joint_value(outcomes, position, potential, *, reference=None):
    """Value identified outcomes for one proposed two-sided action.

    An outcome contains probability, terminal mid, signed execution legs
    (buy positive, sell negative) at their own prices, and total execution
    costs. A pending cancellation is not proof its leg has disappeared.
    """
    mass = spread = adverse = fees = inventory = 0.
    for probability, terminal, legs, costs in outcomes:
        if probability < 0 or not all(map(isfinite, (probability, terminal, costs))):
            raise ValueError("invalid outcome")
        after = position
        mark = terminal if reference is None else reference
        fees += probability * costs
        for lots, price in legs:
            if not isinstance(lots, int) or not isfinite(price) or price <= 0:
                raise ValueError("invalid execution leg")
            after += lots
            spread += probability * lots * (mark-price)
            adverse += probability * lots * (mark-terminal)
        inventory += probability * (potential(after)-potential(position))
        mass += probability
    value = spread - adverse - fees - inventory
    if not isfinite(value) or abs(mass-1.) > len(outcomes)*2**-52:
        raise ValueError("incomplete joint distribution")
    if reference is not None:
        return dict(spread=spread, adverse=adverse, fees=fees, inventory=inventory, value=value)
    return value


def optimal_block(samples, minimum, cap, cost):
    """Research objective for an identified conditional distribution.

    Each atom is (probability, reachable lots, net signed ticks per lot).
    cost(n) is the convex incremental inventory potential at n lots.
    Between consecutive service endpoints the objective is concave.
    No assumption that the marginal has one sign change across endpoints.
    """
    if (minimum < 1 or cap < 0 or not samples or cost(0) != 0
            or any(not isfinite(p) or p < 0 or not isinstance(v, int) or v < 0
                   or not isfinite(edge) for p, v, edge in samples)
            or abs(sum(p for p, _, _ in samples)-1) > len(samples)*2**-52):
        raise ValueError("invalid conditional law")
    best = (0., 0)
    fixed = 0.
    groups = defaultdict(list)
    groups[cap]  # A legal minimum may lie beyond the last service atom.
    for p, v, b in samples:
        groups[min(v, cap)].append((p, b))
    # Build tails from the right. Subtracting probability masses from
    # one can leave a spurious positive slope on an unreachable plateau.
    tails = {}
    active = gain = 0.
    for right in sorted(groups, reverse=True):
        active += fsum(p for p, _ in groups[right])
        gain += fsum(p*b for p, b in groups[right])
        tails[right] = active, gain
    left = 1
    for right, atoms in sorted(groups.items()):
        active, gain = tails[right]
        def value(n):
            result = fixed + n*gain - active*cost(n)
            if not isfinite(result):
                raise ValueError("invalid utility")
            return result
        lo, hi = max(left, minimum), right
        if lo <= hi:
            while lo < hi:
                m = (lo+hi)//2
                if value(m+1) > value(m):
                    lo = m+1
                else:
                    hi = m
            best = max(best, (value(lo), -lo))
        for p, b in atoms:
            fixed += p*(right*b-cost(right))
        left = right+1
    return -best[1], best[0]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=argparse.FileType("r"))
    parser.add_argument("reports", type=argparse.FileType("r"))
    args = parser.parse_args()
    units = json.loads(next(args.trace))
    windows = [(t, item["horizon_ns"], mid, raw, published, y)
               for report in map(json.loads, args.reports) for item in report["intervals"]
               for t, mid, raw, published, y in item["selected_windows"]]
    if len({(t, h) for t, h, *_ in windows}) != len(windows):
        parser.error("duplicate selected forecast")
    if not windows:
        parser.error("no matured selected windows")
    for result in summarize(row for run in sessions(map(json.loads, args.trace))
                            for row in observations(run, windows, **units)):
        print(json.dumps(result, allow_nan=False))

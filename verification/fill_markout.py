"""Read one instrument's ordered runlog-summary segments. No trading dependencies.

python3 verification/fill_markout.py /path/to/runlog-summary-*.ndjson
Use --tick-atoms N from the contract if command_preparation is unavailable.
All horizons are research labels. Local time measures visible prices at private
receipt + H using observed_ns. The ticker series uses ticker_ns at the same
private origin, distinct from the later observation time. Native time measures the last transaction-time BBO through
execution + H, only after a strictly later native ticker proves the endpoint.
No conversion between clocks. A sparse price-transition log may censor native
labels in quiet periods. Never pool these labels with the local series.
"""
import argparse
from bisect import bisect_left, bisect_right
from collections import Counter, defaultdict
import json
from pathlib import Path
import re

HORIZONS = (10, 50, 100, 150, 200, 250, 500, 1000, 5000, 10000)


class TouchSeries:
    def __init__(self, name, field):
        self.name, self.field = name, field
        self.native = name == "exchange"
        self.blocks = []
        self.reset()

    def reset(self):
        self.identity = self.sequence = self.block = None

    def add(self, d):
        t = d.get(self.field)
        prices = d.get("bid_ask_atoms")
        identity = d.get("epoch"), d.get("connection")
        seq = d.get("native_sequence")
        if (t is None or not prices or not 0 < prices[0] < prices[1]
                or (self.native and (identity[0] is None or seq is None))):
            self.reset()
            return
        if (identity != self.identity or self.block is None or t < self.block[0][-1]
                or (self.native and (seq < self.sequence or
                    (seq == self.sequence and (sum(prices) != self.block[1][-1] or t != self.block[0][-1]))))):
            self.block = ([], [])
            self.blocks.append(self.block)
        self.identity, self.sequence = identity, seq
        self.block[0].append(t)
        self.block[1].append(sum(prices))

    def endpoint(self, start, h, end):
        if start is None:
            return None, "missing_origin"
        target = start + h * (1 if self.native else 1_000_000)
        candidates = []
        for block in self.blocks:
            times, mids = block
            if bisect_left(times, start) == 0:
                continue
            if self.native:
                if times[-1] <= target:
                    continue
            elif times[-1] < target and not (block is self.block and end >= target):
                continue
            candidates.append(mids[bisect_right(times, target) - 1])
        if len(candidates) == 1:
            return candidates[0], None
        return None, ("overlap" if candidates else "incomplete_interval")


def session(records):
    fills = {}
    series = (TouchSeries("local", "observed_ns"), TouchSeries("ticker", "ticker_ns"),
              TouchSeries("exchange", "transaction_ms"))
    end = 0
    for event in records:
        k = event["reason"]
        d = event.get("diagnostic") or {}
        if k == "observed_touch":
            for clock in series:
                clock.add(d)
        elif k == "process_exit_clean":
            end = event["mono_ns"]
        elif k == "fill_booking":
            key = d["trade_id"]
            if d.get("newly_booked"):
                if key in fills:
                    raise ValueError("Repeated first booking")
                fills[key] = d.copy()
            elif key in fills:
                previous = fills[key]
                if "fee_delta_18" in previous and "fee_delta_18" in d:
                    previous["fee_delta_18"] = int(previous["fee_delta_18"]) + int(d["fee_delta_18"])
                else:
                    previous.pop("fee_delta_18", None)
                previous["fee_known"] = d.get("fee_known", False)
                for field in ("maker", "quantity_atoms", "price_atoms", "side", "native_trade_id", "execution_ms"):
                    if d.get(field) is not None:
                        if fills[key].get(field) not in (None, d[field]):
                            raise ValueError("Conflicting rebooking")
                        fills[key][field] = d[field]
    return list(fills.values()), series, end


def analyze(sessions, tick_atoms):
    if not isinstance(tick_atoms, int) or tick_atoms <= 0:
        raise ValueError("Missing positive contract tick_atoms")
    seen = {}
    groups = defaultdict(list)
    skipped = defaultdict(Counter)
    fees = defaultdict(list)
    for fills, clocks, end in sessions:
        for d in fills:
            native_id = d.get("native_trade_id")
            key = ("local", d["trade_id"]) if native_id is None else ("exchange", native_id)
            signature = tuple(d.get(n) for n in ("price_atoms", "quantity_atoms", "side", "execution_ms", "maker"))
            if key in seen:
                if seen[key] != signature:
                    raise ValueError("Conflicting trade identity")
                continue
            seen[key] = signature
            price, qty, side, executed, maker = signature
            role = {True: "maker", False: "non_maker", None: "unknown"}[maker]
            for clock in clocks:
                start = executed if clock.native else d.get("receive_ns")
                for h in HORIZONS:
                    group = (clock.name, role, h)
                    mid2, reason = clock.endpoint(start, h, end)
                    if not price or not qty or side not in (-1, 1):
                        reason = "missing_fill"
                    if reason:
                        skipped[group][reason] += 1
                    else:
                        groups[group].append((side * (mid2 - 2 * price), qty))
                        gross = int(d.get("gross_cash_18", 0))
                        if d.get("fee_known") and "fee_delta_18" in d and gross * side < 0:
                            # Convert exact signed cash fees via this fill's notional.
                            fees[group].append(int(d["fee_delta_18"]) * qty * price / abs(gross))
    for clock, role, h in sorted(set(groups) | set(skipped)):
        group = clock, role, h
        values = sorted(groups[group])
        n = len(values)
        volume = sum(q for _, q in values)
        scale = 2 * tick_atoms
        net = None
        if volume and len(fees[group]) == n:
            net = (sum(g*q for g, q in values) / 2 - sum(fees[group])) / (tick_atoms*volume)
        yield dict(net_weighted_ticks=net, known_fee_observations=len(fees[group]), clock=clock, role=role, horizon_ms=h, observations=n, censored=dict(skipped[group]),
                   quantity_atoms=volume, negative=sum(g < 0 for g, _ in values),
                   zero=sum(g == 0 for g, _ in values),
                   weighted_ticks=sum(g*q for g, q in values)/(scale*volume) if volume else None,
                   **{f"p{p}_ticks": values[(n-1)*p//100][0]/scale if n else None for p in (10, 50, 90)})


def load(paths, tick):
    runs = defaultdict(dict)
    ticks = set() if tick is None else {tick}
    for path in set(paths):
        m = re.fullmatch(r"(runlog-summary-\d+-\d+)-(\d+)-cap\d+\.ndjson", path.name)
        if not m:
            raise ValueError(f"Not a runlog-summary segment: {path}")
        run, index = m[1], int(m[2])
        if index in runs[run]:
            raise ValueError("Duplicate segment")
        runs[run][index] = path

    def records(parts):
        for index in range(len(parts)):
            if index not in parts:
                raise ValueError("Missing runlog segment")
            with parts[index].open() as stream:
                for line in stream:
                    event = json.loads(line)
                    if event["reason"] == "command_preparation":
                        value = (event.get("diagnostic") or {}).get("tick_atoms")
                        if value is not None:
                            ticks.add(value)
                    yield event

    sessions = [session(records(parts)) for _, parts in sorted(runs.items())]
    if len(ticks) != 1:
        raise ValueError("Need one verified tick size, use --tick-atoms when absent")
    return analyze(sessions, ticks.pop())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("segments", type=Path, nargs="+")
    parser.add_argument("--tick-atoms", type=int)
    args = parser.parse_args()
    for row in load(args.segments, args.tick_atoms):
        print(json.dumps(row))

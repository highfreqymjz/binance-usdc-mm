#!/usr/bin/env python3
"""Audit public, passive-side markouts. No hypothetical orders or fills.
Run with a directory containing the pinned Binance USD-M daily ZIP files.
"""
import csv
import hashlib
import io
import json
import sys
import zipfile
from datetime import datetime, timezone
from collections import Counter, defaultdict
from decimal import Decimal
from pathlib import Path

SHA = {
    "SOLUSDC-aggTrades-2024-03-28.zip": "3e2a594726180f442572a8b2f9c5df1ad07c1438edf1171c93b6a2ba5a4fdb1f",
    "SOLUSDC-aggTrades-2024-03-29.zip": "c4fdd9d1570ce556b86dd962bd1e13cec5421b1c1ae2937f3529b3946d41e927",
    "SOLUSDC-aggTrades-2024-03-30.zip": "ccbb6b097a8f59b14ef47bae569f52305391b3ef4df303918b4b5b973ce5b519",
    "SOLUSDC-bookTicker-2024-03-28.zip": "50adad32e75a8a27dedd5511f3a5582f8c726560d47feb5cc41ebe5fc56b685c",
    "SOLUSDC-bookTicker-2024-03-29.zip": "d885d79518181dfccb02cb59061d0315c8dc144cbf841b573a1da966bbd77b91",
    "SOLUSDC-bookTicker-2024-03-30.zip": "8467e95e12b88e8c4abe70041992ce439e227c53cd3edd085cc6e28a2480863d",
}


def rows(root, kind, day):
    path = root / f"SOLUSDC-{kind}-{day}.zip"
    if hashlib.sha256(path.read_bytes()).hexdigest() != SHA[path.name]:
        raise ValueError(f"wrong archive: {path}")
    with zipfile.ZipFile(path) as z, z.open(path.stem + ".csv") as raw:
        reader = csv.reader(io.TextIOWrapper(raw))
        next(reader)
        yield from reader


def units(value, scale):
    x = Decimal(value) * scale
    if x != int(x):
        raise ValueError("not on observed grid")
    return int(x)


def book(root, day):
    last_t = last_e = 0
    for _, bid, bq, ask, aq, t, e in rows(root, "bookTicker", day):
        t, e = int(t), int(e)
        if t < last_t or e < last_e:
            raise ValueError("unsorted BBO")
        last_t, last_e = t, e
        yield (t, e, units(bid, 1000), units(ask, 1000), units(bq, 100), units(aq, 100))


def audit(root, day):
    noon = int(datetime.fromisoformat(day).replace(tzinfo=timezone.utc, hour=12).timestamp()) * 1000
    # Independent chronological cursors. Features only use BBOs whose
    # exchange event AND transaction timestamps strictly precede the print.
    # The label is the first BBO with a strictly later transaction timestamp.
    past, future = book(root, day), book(root, day)
    current, after, before = next(past), next(future), None
    training = defaultdict(int)
    exit_training = defaultdict(int)
    hourly = defaultdict(Counter)
    n = Counter()
    groups = defaultdict(Counter)
    last = 0
    for _, price, qty, _, _, time, buyer_maker in rows(root, "aggTrades", day):
        t = int(time)
        if t < last or buyer_maker not in ("true", "false"):
            raise ValueError("invalid trade")
        last = t
        n["trades"] += 1
        while current and max(current[:2]) < t:
            before, current = current, next(past, None)
        while after and after[0] <= t:
            after = next(future, None)
        if before is None or after is None:
            n["censored"] += 1
            continue
        _, _, bid, ask, bq, aq = before
        sign = 1 if buyer_maker == "true" else -1
        p, q = units(price, 1000), units(qty, 100)
        if not (0 < bid < ask and bq > 0 and aq > 0 and 0 < after[2] < after[3]):
            n["invalid_touch"] += 1
            continue
        if p != (bid if sign == 1 else ask):
            n["away_or_stale"] += 1
            continue
        # Twice the signed change in ticks. No fee, private FIFO, exit
        # cost, fill probability or inventory cash inferred from prints.
        delta = sign * (after[2] + after[3] - 2 * p)
        # Opposite action at the displayed touch, ignoring fees, size
        # and latency. A sensitivity measure, never an executable exit.
        exit_delta = sign * ((after[2] if sign == 1 else after[3]) - p)
        key = (sign, ask - bid, (bq > aq) - (bq < aq))
        if t < noon:
            if max(after[:2]) >= noon:
                n["split_censored"] += 1
                continue
            training[key] += q * delta
            exit_training[key] += q * exit_delta
            n["train"] += 1
            continue
        group = ("unknown" if key not in training else
                 "train_nonnegative" if training[key] >= 0 else "train_negative")
        names = ["holdout", group]
        if key in exit_training and exit_training[key] >= 0:
            names.append("train_exit_nonnegative")
        for name in names:
            c = groups[name]
            c["prints"] += 1
            c["nonnegative"] += delta >= 0
            c["at_least_0.1bp"] += delta * 50000 >= p
            c["signed"] += delta * q
            c["exit"] += exit_delta * q
            c["exit_nonnegative"] += exit_delta >= 0
            c["elapsed_ms_sum"] += after[0] - t
            c["notional"] += p * q
            hourly[name][t // 3600000] += delta * q
    for name, c in groups.items():
        c["active_hours"] = len(hourly[name])
        c["hours_mid_negative"] = sum(x < 0 for x in hourly[name].values())
        c["mean_lag_ms"] = c.pop("elapsed_ms_sum") / c["prints"]
        c["exit_touch_bp"] = 10000 * c.pop("exit") / c["notional"]
        c["notional_weighted_bp"] = 5000 * c.pop("signed") / c.pop("notional")
    assert sum(v for k, v in n.items() if k != "trades") + groups["holdout"]["prints"] == n["trades"]
    assert sum(groups[k]["prints"] for k in ("train_negative", "train_nonnegative", "unknown")) == groups["holdout"]["prints"]
    return {"counts": n, "public_prints": groups}


if __name__ == "__main__":
    days = sorted({name[-14:-4] for name in SHA})
    print(json.dumps({day: audit(Path(sys.argv[1]), day) for day in days}, indent=2, sort_keys=True))

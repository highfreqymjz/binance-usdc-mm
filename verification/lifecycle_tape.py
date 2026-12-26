"""Adapt normalized Binance Futures ETHUSDC quotes/trades to the public service fixture.

No L2 inference, simulation, or private data. The ordinary-volume column is
a proxy when only total trade sizes were captured. The Rust fixture checks
determinism on closed spells and is not an account return estimator.
"""
import csv
import gzip
from pathlib import Path
import sys
from decimal import Decimal


def fixed(text, digits):
    x = Decimal(text)
    if not x.is_finite() or x <= 0 or x.scaleb(digits) != x.scaleb(digits).to_integral_value():
        raise ValueError("invalid quantity or price grid")
    return format(x, "f").rstrip("0").rstrip(".") if "." in format(x, "f") else format(x, "f")


def convert(root, month, out):
    end = (int(month_start(month)) + 7200) * 1_000_000
    for kind in ("quotes", "trades"):
        last = 0
        with gzip.open(root / (month + kind + ".gz"), "rt") as stream:
            for row in csv.DictReader(stream):
                if row["exchange"] != "binance-futures" or row["symbol"] != "ETHUSDC":
                    raise ValueError("wrong instrument")
                tx, local = int(row["timestamp"]), int(row["local_timestamp"])
                if local < last:
                    raise ValueError("out-of-order receipt")
                last = local
                if local >= end:
                    break
                if kind == "quotes":
                    bid, ask = (fixed(row[s + "_price"], 2) for s in ("bid", "ask"))
                    b, a = (fixed(row[s + "_amount"], 3) for s in ("bid", "ask"))
                    if Decimal(bid) >= Decimal(ask):
                        raise ValueError("crossed quote")
                    fields = ("bookTicker", bid, ask, b, a, 0, 0, 0, "-")
                else:
                    if row["side"] not in ("buy", "sell"):
                        raise ValueError("unknown aggressor")
                    n = fixed(row["amount"], 3)
                    fields = ("aggTrade", 0, 0, 0, 0, int(row["side"] == "sell"),
                              fixed(row["price"], 2), n, n)
                print(local * 1000, local * 1000, tx // 1000, *fields, sep="\t", file=out)


def month_start(month):
    from datetime import datetime, timezone
    return datetime.strptime(month, "%Y%m").replace(tzinfo=timezone.utc).timestamp()


if __name__ == "__main__":
    convert(Path(sys.argv[1]), sys.argv[2], sys.stdout)

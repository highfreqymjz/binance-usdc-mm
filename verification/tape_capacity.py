"""Public tape capacity arithmetic only. No simulated orders or fills."""
import argparse
import csv
import hashlib
import io
import json
import zipfile
from collections import defaultdict
from decimal import Decimal
from pathlib import Path


def minimum_cap(notionals, target):
    # Invert sum min(cap, v_i) exactly up to Decimal division.
    left = target
    for n, value in enumerate(sorted(notionals)):
        remaining = len(notionals) - n
        if left <= value * remaining:
            return left / remaining
        left -= value
    return None


def audit(archive, target):
    packets = defaultdict(list)
    with zipfile.ZipFile(archive) as z:
        name, = z.namelist()
        with z.open(name) as source:
            last = None
            for r in csv.DictReader(io.TextIOWrapper(source)):
                i, t = int(r["agg_trade_id"]), int(r["transact_time"])
                if last and (i != last[0]+1 or t < last[1]):
                    raise ValueError("discontinuous or reordered aggregate trades")
                last = i, t
                price, qty = Decimal(r["price"]), Decimal(r["quantity"])
                if not (price.is_finite() and qty.is_finite() and price > 0 and qty > 0):
                    raise ValueError("invalid trade")
                side = {"true": 1, "false": -1}[r["is_buyer_maker"]]
                packets[t].append((side, price, price*qty))
    times = list(packets)
    if not times or times[0]//86400000 != times[-1]//86400000:
        raise ValueError("supply one UTC day of millisecond trades")
    notionals = [v for p in packets.values() for _, _, v in p]
    total = sum(notionals)
    multi = [p for p in packets.values() if len(p) > 1]
    return dict(file=name, sha256=hashlib.sha256(archive.read_bytes()).hexdigest(),
                records=len(notionals), timestamps=len(times), multi_timestamps=len(multi),
                multi_notional_share=sum(v for p in multi for _, _, v in p)/total,
                mixed_side_timestamps=sum(len({s for s, _, _ in p}) > 1 for p in multi),
                total=total, target=target, share=target/total,
                mean_required_per_record=target/len(notionals),
                optimistic_per_record_cap=minimum_cap(notionals, target))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("daily_target", type=Decimal, help="same quote unit as the archive")
    args = parser.parse_args()
    if not args.daily_target.is_finite() or args.daily_target <= 0:
        parser.error("expected a positive daily target")
    print(json.dumps(audit(args.archive, args.daily_target), default=str, indent=2))

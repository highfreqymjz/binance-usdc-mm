"""Summarize cumulative research JSONL at report resolution, from disjoint matured interval panels."""
import argparse
from collections import Counter, defaultdict
import json
import sys
from math import sqrt


def totals(panel):
    result = Counter(matured=panel["matured"])
    signal = panel["signal"]
    for k in ("sum_x","sum_y","sum_xx","sum_yy","sum_xy","signed_n","hits"):
        result[k] = signal[k]
    for name in ("common", "moving"):
        data = panel[name]
        n = data["windows"]
        result[name] = n
        if n:
            for model in ("mid", "micro", "hawkes"):
                result[name + "_" + model] = n * data[model + "_mse"]
    for side, data in zip(("bid", "ask"), panel["consumption_bid_ask"], strict=True):
        for key, value in data.items():
            result[side + "_" + key] = value
    return result


def summarize(r):
    def skill(loss, base):
        return 1 - r[loss] / r[base] if r[base] > 0 else None

    n = r["common"]
    x, y, xx, yy, xy = (r["sum_"+key] for key in ("x","y","xx","yy","xy"))
    vx, vy = n*xx-x*x, n*yy-y*y
    result = {"matured": r["matured"], "signal": {
        "correlation": (n*xy-x*y)/sqrt(vx*vy) if vx>0 and vy>0 else None,
        "slope": xy/xx if xx>0 else None, "signed_n": r["signed_n"],
        "hit_rate": r["hits"]/r["signed_n"] if r["signed_n"] else None,
        "rms_x": sqrt(xx/n) if n and xx>=0 else None,
        "rms_y": sqrt(yy/n) if n and yy>=0 else None,
        "gain_ticks2": (2*xy-xx)/n if n else None}}
    for name in ("common", "moving"):
        result[name] = {"n": r[name], **{
            "hawkes_vs_" + model: skill(name + "_hawkes", name + "_" + model)
            for model in ("mid", "micro")}}
    for side in ("bid", "ask"):
        n, count, x, y, warned, xy, xx, yy = (
            r[side+"_"+k] for k in ("n","threatened_n","sum_x","sum_y",
                                     "threatened_sum_y","sum_xy","sum_xx","sum_yy"))
        post = r[side+"_post_sum"]
        flagged = r[side+"_threatened_post_sum"]
        result[side] = dict(n=n,
                            warned_post=flagged/count if count else None,
                            other_post=(post-flagged)/(n-count) if n>count else None, adverse_ticks=(y-x)/n if n else None,
                            threatened_n=count,
                            warned_move=warned/count if count else None,
                            other_move=(y-warned)/(n-count) if n>count else None,
                            skill=(2*xy-xx)/yy if yy else None)
    return result


def segments(records, seconds, selected_only=False):
    start = last = None
    blocks = defaultdict(Counter)
    all_rows = Counter()
    for record in records:
        now = record["as_of_ns"]
        if start is None:
            start = now
        if last is not None and now < last:
            raise ValueError("mixed runs or clock regression")
        last = now
        block = blocks[(now - start) // (seconds * 10**9)]
        for item in record["intervals"]:
            if selected_only and not item["selected_at_origin"]:
                continue
            delta = totals(item["comparison"])
            block.update(delta)
            all_rows.update(delta)
    for index, block in sorted(blocks.items()):
        yield dict(from_report_seconds=index * seconds, **summarize(block))
    yield dict(total=True, **summarize(all_rows))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("seconds", type=int)
    parser.add_argument("--selected-only", action="store_true")
    args = parser.parse_args()
    if args.seconds <= 0:
        parser.error("segment duration must be positive")
    for item in segments(map(json.loads, sys.stdin), args.seconds, args.selected_only):
        print(json.dumps(item, allow_nan=False))

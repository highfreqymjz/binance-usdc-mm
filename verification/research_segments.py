"""Summarize cumulative research JSONL at report resolution, from disjoint matured interval panels."""
import argparse
from collections import Counter, defaultdict
import json
import sys
from math import sqrt


def totals(panel):
    result = Counter(matured=panel["matured"])
    for k in ("windows", "count_ss", "mapping_ss", "twice_cross", "total_ss"):
        result["err_"+k] = panel["error_ticks2"][k]
    result["paired"] = panel["paired_models"]
    for i, loss in zip(range(4), panel["m0_m1_m2_m3_ss"], strict=True):
        result[f"m{i}"] = loss
    for side, flow in zip(("bid", "ask"), panel["normal_flow_bid_ask"], strict=True):
        for k in ("windows", "lots", "change_ticks", "lots_change_ticks"):
            result[side+"_flow_"+k] = flow[k]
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
    result["selected"] = dict(windows=r["selected_n"],
                              mid_wins=r["selected_mid_wins"],
                              published_vs_mid=skill("selected_loss", "selected_mid"),
                              raw_vs_mid=skill("selected_raw", "selected_mid"))
    n = r["err_windows"]
    result["error_ticks2"] = dict(windows=n, **{
        k: r["err_"+k]/n if n else None
        for k in ("count_ss", "mapping_ss", "twice_cross", "total_ss")})
    n = r["paired"]
    result["paired_models"] = dict(windows=n, mse=[
        r[f"m{i}"]/n if n else None for i in range(4)])
    for side, sign in (("bid", 1), ("ask", -1)):
        count, v, y, vy = (r[side+"_flow_"+k] for k in
                          ("windows", "lots", "change_ticks", "lots_change_ticks"))
        result[side]["public_flow"] = dict(
            windows=count, mean_lots=v/count if count else None,
            mean_lots_change=vy/count if count else None,
            weighted_change_ticks=vy/v if v else None,
            signed_covariance=sign*(vy/count-(v/count)*(y/count)) if count else None)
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
            if item["selected_windows"] and not item["selected_at_origin"]:
                raise ValueError("non-selected panel contains published forecasts")
            if selected_only and not item["selected_at_origin"]:
                continue
            delta = totals(item["comparison"])
            for _, _, raw, published, change in item["selected_windows"]:
                delta["selected_n"] += 1
                delta["selected_mid_wins"] += int(published == 0 and raw != 0)
                delta["selected_loss"] += (change-published)**2
                delta["selected_raw"] += (change-raw)**2
                delta["selected_mid"] += change**2
            block.update(delta)
            all_rows.update(delta)
    for index, block in sorted(blocks.items()):
        yield dict(from_report_seconds=index * seconds, **summarize(block))
    # Ratio-of-sums cluster standard error, with reports grouped by time.
    # Empty blocks carry no observations. Never infer precision from window count.
    active = [b for b in blocks.values() if b["paired"]]
    count, n = len(active), all_rows["paired"]
    se = []
    for model in ("m1", "m2", "m3"):
        if count < 2:
            se.append(None)
            continue
        gain = (all_rows["m0"]-all_rows[model])/n
        residual = sum((b["m0"]-b[model]-gain*b["paired"])**2 for b in active)
        se.append(sqrt(count/(count-1)*residual)/n)
    yield dict(total=True, paired_blocks=count, gain_vs_mid_block_se=se, **summarize(all_rows))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("seconds", type=int)
    parser.add_argument("--selected-only", action="store_true")
    args = parser.parse_args()
    if args.seconds <= 0:
        parser.error("segment duration must be positive")
    for item in segments(map(json.loads, sys.stdin), args.seconds, args.selected_only):
        print(json.dumps(item, allow_nan=False))

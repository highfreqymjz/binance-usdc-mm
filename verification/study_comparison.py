"""Evaluate four frozen predictors on the same selected origin/endpoint pairs.

Run: python3 -B verification/study_comparison.py /path/to/capture
Block membership is by forecast origin, never label arrival. No account data.
"""
import argparse
from collections import defaultdict
from bisect import bisect_right
from decimal import Decimal
from heapq import heappush, heappop
from itertools import islice
import json
from math import fsum
from pathlib import Path

import numpy as np
if __package__:
    from .joint_price import forecasts
else:
    from joint_price import forecasts


def packets(wire, visibility):
    """One contiguous bridged stream. Snapshot and bridge are off wire."""
    previous_mid = last_ns = None
    for raw, seen in zip(wire, islice(visibility, 2, None), strict=True):
        read, now, wall, *sizes = map(int, seen.split())
        if len(sizes) != 4 or read > now or (last_ns is not None and now < last_ns):
            raise ValueError("invalid visibility tape")
        last_ns = now
        _, _, _, kind, bid, ask, _, _, maker_bid, _, _, _ = raw.split()
        event = np.zeros(8)
        event[:4] = sizes
        jump = 0.
        if kind == "bookTicker":
            b, a = Decimal(bid)*100, Decimal(ask)*100
            if not (0 < b < a and int(b) == b and int(a) == a):
                raise ValueError("off-tick or invalid SOLUSDC book")
            mid = float((a+b)/2)
            if previous_mid is not None and mid != previous_mid:
                event[6 if mid > previous_mid else 7] = 1.
                jump = abs(mid-previous_mid)
            previous_mid = mid
        elif kind == "aggTrade":
            if maker_bid not in ("0","1"):
                raise ValueError("unidentified aggressor")
            event[4+int(maker_bid)] = 1.
        elif kind not in ("depthUpdate","markPriceUpdate"):
            raise ValueError(f"unknown event {kind}")
        yield now, event, jump


def imbalance_forecasts(labels, pool=False):
    """Causal OLS. The squared normalized overlap of [0,H] and [0,h]
    weights a settled row by min(H,h)/max(H,h). No bandwidth or buckets.
    Two Fenwick trees store the h-weighted prefix and 1/h-weighted suffix.
    Offline coordinate compression uses no labels or future weight mass.
    """
    horizons = [1 if pool else r["end_ns"]-r["start_ns"] for r in labels]
    knots = sorted(set(horizons))
    n = len(knots)
    left, right = np.zeros((2, n+1, 2))
    waiting = []

    def add(tree, pos, xx, xy):
        while pos <= n:
            tree[pos,0] += xx
            tree[pos,1] += xy
            pos += pos & -pos

    def total(tree, pos):
        out = np.zeros(2)
        while pos:
            out += tree[pos]
            pos -= pos & -pos
        return out

    for i, row in enumerate(labels):
        while waiting and waiting[0][0] <= row["start_ns"]:
            _, j = heappop(waiting)
            x, y, h = labels[j]["imbalance"], labels[j]["y"], horizons[j]
            k = bisect_right(knots, h)
            add(left, k, x*x*h, x*y*h)
            add(right, n+1-k, x*x/h, x*y/h)
        H = horizons[i]
        k = bisect_right(knots, H)
        xx, xy = total(left,k)/H + total(right,n-k)*H
        yield row["imbalance"]*xy/xx if xx > 0 else None
        heappush(waiting, (row["available_ns"],i))


def load_capture(root, probe_ms=None, diagnostics=None):
    labels = []
    beta = published = first = None
    with (root/"report10").open() as report:
        for line in report:
            d = json.loads(line)
            t = d["as_of_ns"]
            if first is None:
                first = t
            if d["installed"] and beta is None and d.get("beta_per_second"):
                published, beta = t, tuple(d["beta_per_second"])
            for item in d["intervals"]:
                if probe_ms is None:
                    labels.extend(item["selected_labels"])
                else:
                    labels.extend(r for r in item.get("probe_labels", ())
                                  if r["end_ns"]-r["start_ns"] == probe_ms*1_000_000)
    labels.sort(key=lambda r:r["start_ns"])
    if first is None or any(not r["start_ns"] < r["end_ns"] <= r["available_ns"] for r in labels):
        raise ValueError("missing report or invalid prediction interval")
    j = sum(1 for r in labels if published is None or r["start_ns"] < published)
    origins = [(r["start_ns"], r["end_ns"], beta) for r in labels[j:]]
    with (root/"wire10.tsv").open() as wire, (root/"data10"/"visibility.tsv").open() as tape:
        stream = packets(wire, tape)
        if diagnostics is not None:
            diagnostics["before_beta"] = j
        offsets = [(None,None)]*j + forecasts(stream, origins, details=True, diagnostics=diagnostics)
        for _ in stream:  # validate the unscored tail and the packet count
            pass
    for r, m1, pooled, m3 in zip(labels, imbalance_forecasts(labels), imbalance_forecasts(labels, pool=True), offsets, strict=True):
        current, fixed = m3
        r.update(M0=0., M1=m1, M1_pooled=pooled, M2=r["x"],
                 M3=current["total"] if current else None,
                 M3_frozen=fixed["total"] if fixed else None,
                 joint=current, joint_frozen=fixed)
    for row, prediction in zip(labels, residual_forecasts(labels), strict=True):
        row["M1_residual"] = prediction
        row["gross"] = (row["x"] + row["stationary_ticks"]
                        if row.get("stationary_ticks") is not None else None)
    return first, published, beta, labels


def skill(loss, reference):
    return 1-loss/reference if reference > 0 else None


def attribution(rows):
    if not rows:
        return None
    errors = [r["y"] - r["x"] for r in rows]
    result = dict(n=len(rows), mse=fsum(e*e for e in errors)/len(rows),
                  count=fsum(r["e_n"]**2 for r in rows)/len(rows))
    parts = []
    for r, error in zip(rows, errors):
        d, stationary = r.get("dynamic_ticks"), r.get("stationary_ticks")
        if d is None or stationary is None:
            continue
        count = r["e_n"]
        parts.append((count, d - stationary - r["x"] - count, stationary, r["y"] - d, error))
    result["identified_n"] = len(parts)
    if not parts:
        return result
    names = ["count", "state", "stationary", "remainder"]
    terms = {name: fsum(row[i]**2 for row in parts)/len(parts)
             for i, name in enumerate(names)}
    for i, a in enumerate(names):
        for j in range(i+1, len(names)):
            terms[a+"__"+names[j]] = 2*fsum(row[i]*row[j] for row in parts)/len(parts)
    result.update(terms=terms, identified_mse=fsum(row[4]**2 for row in parts)/len(parts),
                  identity_max_abs_error=max(abs(fsum(row[:4])-row[4]) for row in parts))
    return result


def residual_forecasts(rows):
    """Two sequential projections. Freeze each innovation before its label matures."""
    pending = []
    ii = ix = zz = zr = 0.
    for n, r in enumerate(rows):
        while pending and pending[0][0] <= r["start_ns"]:
            _, _, i, x, z, residual = heappop(pending)
            ii += i*i
            ix += i*x
            if z is not None and residual is not None:
                zz += z*z
                zr += z*residual
        i, x, m = r["imbalance"], r["M2"], r["M1"]
        z = x - i*(ix/ii) if ii else None
        yield m + z*(zr/zz) if m is not None and z is not None and zz else None
        heappush(pending, (r["available_ns"], n, i, x, z, r["y"]-m if m is not None else None))


def movement_panel(rows, model):
    # Ex-post magnitude strata only. Keep all observed tick magnitudes.
    groups = defaultdict(list)
    for r in rows:
        x, y = r[model], r["y"]
        groups[y].append((x, 2*x*y-x*x))
    return [dict(move_ticks=y, n=len(v), mean_prediction=fsum(x for x,_ in v)/len(v),
                 gain_ticks2=fsum(g for _,g in v)) for y,v in sorted(groups.items())]


def calibration(rows, model):
    pairs = [(r[model], r["y"]) for r in rows if r.get(model) is not None]
    n = len(pairs)
    if not n:
        return dict(n=0)
    moving = [(x,y) for x,y in pairs if y != 0]
    signaled = [(x,y) for x,y in moving if x != 0]
    xx = fsum(x*x for x,y in pairs)
    xy = fsum(x*y for x,y in pairs)
    yy = fsum(y*y for x,y in pairs)
    return dict(n=n, move_share=len(moving)/n, moving_signaled=len(signaled),
                mean_absolute_move_if_moved=fsum(abs(y) for x,y in moving)/len(moving) if moving else None,
                up_given_move=sum(y>0 for x,y in moving)/len(moving) if moving else None,
                direction_accuracy=sum(x*y>0 for x,y in signaled)/len(signaled) if signaled else None,
                forecast_rms=(xx/n)**.5, outcome_rms=(yy/n)**.5,
                upward_signal_share=sum(x>0 for x,y in pairs)/n,
                slope=xy/xx if xx else None, gain_ticks2=2*xy-xx)


def paired(rows, m1="M1"):
    models = ("M0",m1,"M2","M3")
    common = [r for r in rows if all(r[k] is not None for k in models)]
    out = dict(selected=len(rows), m1=sum(r[m1] is not None for r in rows),
               m3=sum(r["M3"] is not None for r in rows), paired=len(common))
    # Do not condition installed skill on the challengers being estimable.
    out["pairwise"] = {}
    for challenger in ("M0", "micro", m1, "M3"):
        subset = [r for r in rows if r[challenger] is not None]
        actual = fsum((r["y"]-r["M2"])**2 for r in subset)
        base = fsum((r["y"]-r[challenger])**2 for r in subset)
        out["pairwise"][challenger] = dict(n=len(subset), M2_skill=skill(actual,base),
            gain_ticks2=base-actual if subset else None)
    # Missing M1 cannot suppress the independent joint vs mid panel.
    out["direct"] = {}
    for predictor, reference in ((m1,"M0"),("M3","M0"),("M3",m1),("M3","M2"),
                                 ("M3_frozen","M0"),("M3","M3_frozen"),("M2","M3_frozen")):
        subset = [r for r in rows if r.get(predictor) is not None and r.get(reference) is not None]
        actual = fsum((r["y"]-r[predictor])**2 for r in subset)
        base = fsum((r["y"]-r[reference])**2 for r in subset)
        out["direct"][f"{predictor}_vs_{reference}"] = dict(n=len(subset),
            skill=skill(actual,base), gain_ticks2=base-actual if subset else None)
    out["calibration"] = {k:calibration(rows,k) for k in (m1,"M2","M3","M3_frozen")}
    for key in ("joint","joint_frozen"):
        parts = [r[key] for r in rows if r.get(key)]
        if parts:
            out[key] = {k:fsum(p[k] for p in parts)/len(parts) for k in parts[0]}
    if m1 == "M1":
        for key, base in [("M1_residual", "M1"), ("gross", "M2"), ("published", "M0")]:
            sample = [r for r in rows if r.get(key) is not None and r.get(base) is not None]
            loss = fsum((r["y"]-r[key])**2 for r in sample)
            reference = fsum((r["y"]-r[base])**2 for r in sample)
            out["direct"][key+"_vs_"+base] = dict(n=len(sample), skill=skill(loss, reference),
                                                   gain_ticks2=reference-loss if sample else None)
    if not common:
        return out
    losses = {k:fsum((r["y"]-r[k])**2 for r in common) for k in models}
    out["common"] = dict(n=len(common), models=models, mse={k:v/len(common) for k,v in losses.items()},
               vs_mid={k:skill(losses[k],losses["M0"]) for k in models[1:]},
               M2_vs_M1=skill(losses["M2"], losses[m1]),
               M3_vs_M2=skill(losses["M3"], losses["M2"]),
               gain_ticks2={k:losses["M0"]-losses[k] for k in models[1:]},
               attribution=attribution(common))
    return out


def summary(root, probe_ms=None):
    if __package__:
        from .study_adverse import load, study
    else:
        from study_adverse import load, study
    missing = defaultdict(int)
    first, published, beta, rows = load_capture(root, probe_ms, missing)
    grouped = defaultdict(list)
    for r in rows:
        grouped[(r["start_ns"]-first)//300_000_000_000].append(r)
    independent = []
    for r in rows:
        if not independent or r["start_ns"] >= independent[-1]["end_ns"]:
            independent.append(r)
    _, *other = load(root, rows)
    shared = [r for r in rows if r["M1"] is not None]
    return dict(m3_missing=missing, probe_ms=probe_ms, price_moves=sum(r["y"] != 0 for r in rows), adverse=study(rows,*other), first_report_ns=first, beta_known_ns=published, beta_per_second=beta,
                paired_movement={k:movement_panel(shared,k) for k in ("M1","M2")},
                selected_attribution=attribution(rows), total=paired(rows), nonoverlap=paired(independent),
                identified=paired([r for r in rows if r["identified"]]), pooled_horizons=paired(rows, "M1_pooled"),
                blocks=[dict(start_min=5*k, **paired(grouped[k])) for k in sorted(grouped)])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory",type=Path)
    parser.add_argument("--probe-ms", type=int, choices=(50,100,250),
                        help="evaluate a single research endpoint instead of selected prices")
    args = parser.parse_args()
    print(json.dumps(summary(args.directory,args.probe_ms),allow_nan=False,indent=2))

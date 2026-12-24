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


def causal_prices(labels):
    """One overlap-weighted information clock for M1 and Hawkes innovations.

    With current feature q, past information A and score B, predict
    q B/(A+q²). No current outcome enters B. Innovation z is the residual
    of x projected on imbalance including the *visible* current (i,x).
    Only settled, origin-frozen innovations train the second regression.
    """
    horizons = [r["end_ns"]-r["start_ns"] for r in labels]
    if any(h <= 0 or r["available_ns"] < r["end_ns"] for h,r in zip(horizons,labels)):
        raise ValueError("invalid horizon or pre-maturity observation")
    knots = sorted(set(horizons))
    n = len(knots)
    left, right = np.zeros((2,n+1,5))
    waiting = []

    def add(tree, k, values):
        while k <= n:
            tree[k] += values
            k += k & -k

    def prefix(tree, k):
        out = np.zeros(5)
        while k:
            out += tree[k]
            k -= k & -k
        return out

    for j,r in enumerate(labels):
        if j and labels[j-1]["start_ns"] > r["start_ns"]:
            raise ValueError("origins out of order")
        while waiting and waiting[0][0] <= r["start_ns"]:
            _, index, m, z = heappop(waiting)
            past, h = labels[index], horizons[index]
            i, x, y = past["imbalance"], past["x"], past["y"]
            values = np.array([i*i, i*y, i*x, z*z if z is not None else 0.,
                               z*(y-m) if z is not None else 0.])
            k = bisect_right(knots,h)
            add(left,k,values*h)
            add(right,n+1-k,values/h)
        H = horizons[j]
        k = bisect_right(knots,H)
        ii,iy,ix,zz,zr = map(float,prefix(left,k)/H + prefix(right,n-k)*H)
        i,x = r["imbalance"],r["x"]
        m = z = joint = None
        if ii > 0:
            m = i*iy/(ii+i*i)
            z = (ii*x-i*ix)/(ii+i*i)
            if zz > 0:
                joint = m + z*zr/(zz+z*z)
        yield m, joint
        heappush(waiting,(r["available_ns"],j,m,z))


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
    for r, (m1, combined), m3 in zip(labels, causal_prices(labels), offsets, strict=True):
        current, fixed = m3
        r.update(M0=0., M1=m1, M1_residual=combined, M2=r["x"],
                 M3=current["total"] if current else None,
                 M3_frozen=fixed["total"] if fixed else None,
                 joint=current, joint_frozen=fixed)
        r["gross"] = r["x"] + r["stationary_ticks"] if r.get("stationary_ticks") is not None else None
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
    # Allocate half of each signed pair interaction to each component.
    # This is an accounting identity on complete rows, not causal attribution.
    result["signed_mse"] = {name:fsum(row[i]*row[4] for row in parts)/len(parts)
                            for i,name in enumerate(names)}
    result.update(terms=terms, identified_mse=fsum(row[4]**2 for row in parts)/len(parts),
                  identity_max_abs_error=max(abs(fsum(row[:4])-row[4]) for row in parts))
    return result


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


def paired(rows):
    m1 = "M1"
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
                                 ("M3_frozen","M0"),("M3","M3_frozen"),("M2","M3_frozen"),
                                 ("M1_residual","M1"),("gross","M2"),("published","M0")):
        subset = [r for r in rows if r.get(predictor) is not None and r.get(reference) is not None]
        actual = fsum((r["y"]-r[predictor])**2 for r in subset)
        base = fsum((r["y"]-r[reference])**2 for r in subset)
        out["direct"][f"{predictor}_vs_{reference}"] = dict(n=len(subset),
            skill=skill(actual,base), gain_ticks2=base-actual if subset else None)
    inc = [r for r in rows if r.get("M1_residual") is not None]
    out["incremental"] = dict(n=len(inc), moves=sum(r["y"] != 0 for r in inc),
        losses={k:fsum((r["y"]-r[k])**2 for r in inc) for k in ("M0","M1","M2","M1_residual")},
        largest_delta=max((abs(r["M1_residual"]-r["M1"]) for r in inc),default=None))
    out["calibration"] = {k:calibration(rows,k) for k in (m1,"M2","M3","M3_frozen")}
    for key in ("joint","joint_frozen"):
        parts = [r[key] for r in rows if r.get(key)]
        if parts:
            out[key] = {k:fsum(p[k] for p in parts)/len(parts) for k in parts[0]}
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
                identified=paired([r for r in rows if r["identified"]]),
                blocks=[dict(start_min=5*k, **paired(grouped[k])) for k in sorted(grouped)])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory",type=Path)
    parser.add_argument("--probe-ms", type=int, choices=(50,100,250),
                        help="evaluate a single research endpoint instead of selected prices")
    args = parser.parse_args()
    print(json.dumps(summary(args.directory,args.probe_ms),allow_nan=False,indent=2))

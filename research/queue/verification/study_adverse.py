"""Public volume and native-time event diagnostics. No simulated fills.

Windows are non-overlapping in visibility time and outcomes are measured in
ticks. Public prints at the origin price are not our available FIFO volume.
Volume pairs use Rust visibility timestamps only. Native matching compares exchange transaction time to local wall time and
does not correct unobserved clock skew.
"""
from argparse import ArgumentParser
from bisect import bisect_left, bisect_right
from collections import defaultdict, Counter
from decimal import Decimal
import json
from pathlib import Path
from statistics import fmean

MS = 1_000_000
HORIZONS = (50, 1000, 5000)


def ticks(price):
    x = Decimal(price) * 100
    if x <= 0 or x != int(x):
        raise ValueError("invalid tick")
    return int(x)


def load(directory, labels=None):
    if labels is None:
        labels = []
        with (directory / 'report10').open() as f:
            for line in f:
                for row in json.loads(line)['intervals']:
                    labels.extend(row['selected_labels'])
    starts = {r['start_ns'] for r in labels}
    origins, books, trades = {}, {}, defaultdict(list)
    top = None
    last_native_ms = 0
    previous = None
    with (directory / 'wire10.tsv').open() as wire, (directory / 'data10/visibility.tsv').open() as tape:
        next(tape)
        next(tape)
        for w, v in zip(wire, tape, strict=True):
            read, now, wall, *counts = map(int, v.split())
            stamp, arrival, exchange, kind, b, a, B, A, maker, p, q, nq = w.split()
            if previous is not None and now < previous:
                raise ValueError('visibility regression')
            previous = now
            if kind == 'bookTicker':
                top = ticks(b), ticks(a)
                if top[0] >= top[1]:
                    raise ValueError('crossed touch')
                books[int(exchange)] = sum(top) / 2
            elif kind == 'aggTrade':
                if maker not in ('0', '1'):
                    raise ValueError('unknown aggressor')
                ordinary = Decimal(nq) if nq != "-" else None
                if ordinary is not None and not 0 <= ordinary <= Decimal(q):
                    raise ValueError("invalid ordinary volume")
                trades[int(exchange)].append((now, int(arrival), 1 if maker == '1' else -1, ticks(p), ordinary))
            if kind in ('bookTicker','aggTrade','depthUpdate'):
                last_native_ms = max(last_native_ms, int(exchange))
            if now in starts:
                if now in origins:
                    raise ValueError('ambiguous origin timestamp')
                origins[now] = wall, top, last_native_ms
    return sorted(labels, key=lambda r:r['start_ns']), origins, books, trades


def volume(rows):
    if not rows:
        return dict(n=0)
    v, y, mid, edge, sign, x = zip(*rows)
    ev, ey = fmean(v), fmean(y)
    evy = fmean(a*b for a,b in zip(v,y))
    cov = evy-ev*ey
    # Public quantity at the original touch, never a synthetic private fill.
    loss = [a*max(-b, 0.) for a,b in zip(v,edge)]
    return dict(n=len(v), consuming=sum(a>0 for a in v), mean_v=ev, mean_y=ey,
                public_weighted_move_ticks=evy/ev if ev else None,
                public_weighted_downside_ticks=fmean(loss)/ev if ev else None,
                largest_loss_share=max(loss)/sum(loss) if sum(loss) else None,
                effective_volume_windows=sum(v)**2/sum(a*a for a in v) if ev else None,
                mean_vy=evy, cov_vy=cov,
                adverse_residual_ticks=sign[0]*fmean(a*(b-c) for a,b,c in zip(v,x,y))/ev if ev else None,
                mean_v_mid_end=fmean(a*(b+c) for a,b,c in zip(v,mid,y)),
                signed_selection_ticks=sign[0]*cov/ev if ev else None,
                public_weighted_edge_ticks=fmean(a*b for a,b in zip(v,edge))/ev if ev else None)


def adverse(rows):
    if not rows:
        return dict(n=0)
    early = [r for r in rows if r[0]>0]
    return dict(n=len(rows), persistent_share=fmean(all(x>0 for x in row) for row in rows),
                adverse_ticks=dict(zip(HORIZONS,map(fmean,zip(*rows)))),
                early=len(early),
                persistent_n=sum(all(x>0 for x in row) for row in early),
                persistent_share_given_early=fmean(all(x>0 for x in row) for row in early) if early else None)


def study(labels, origins, books, trades):
    times = sorted(books)
    trade_times = sorted(trades)
    visible = sorted(((now,s,p,nq) for prints in trades.values()
                      for now,_,s,p,nq in prints), key=lambda row: row[0])
    visible_ns = [row[0] for row in visible]
    stats = Counter(selected=len(labels))
    volumes, moves = defaultdict(list), defaultdict(list)
    challengers = ("M1","M2","M3","M3_frozen")
    incremental = ("M1","M1_residual","M2")
    last_end = last_native = -1
    for r in labels:
        start, end = r['start_ns'], r['end_ns']
        if start < last_end:
            stats['overlap'] += 1
            continue
        last_end = end
        if start not in origins:
            stats['unknown_origin'] += 1
            continue
        wall, top, observed_ms = origins[start]
        if not top or sum(top)/2 != r['mid']:
            stats['touch_mismatch'] += 1
            continue
        stats['matched'] += 1
        qty = {1:Decimal(0), -1:Decimal(0)}
        # Y is the last visible midpoint by end, so V must be from exactly
        # the same (start,end] interval. A delayed print is not a prediction
        # of a future native event and is ineligible for the warning panel.
        for _,s,p,nq in visible[bisect_right(visible_ns,start):bisect_right(visible_ns,end)]:
            if p == top[int(s<0)] and qty[s] is not None:
                qty[s] = qty[s] + nq if nq is not None else None
        lo = bisect_right(trade_times, max(observed_ms, wall//MS))
        hi = bisect_right(trade_times, (wall + end - start)//MS)
        for t in trade_times[lo:hi]:
            if t <= last_native:
                continue
            last_native = t
            prints = trades[t]
            if any(now <= start or arrival <= wall for now,arrival,*_ in prints):
                stats['ambiguous_time'] += 1
                continue
            if len({x[2] for x in prints}) != 1:
                stats['mixed_ms'] += 1
                continue
            i = bisect_left(times, t)
            if not i or t+max(HORIZONS) > times[-1]:
                stats['censored'] += 1
                continue
            side = prints[0][2]
            before = books[times[i-1]]
            outcome = [
                -side*(books[times[bisect_right(times,t+h)-1]]-before) for h in HORIZONS]
            warning = -side*r['x']>0
            moves[side, 'all', warning].append(outcome)
            if r.get('M3') is not None:
                moves[side, 'M2', warning].append(outcome)
                moves[side, 'M3', -side*r['M3']>0].append(outcome)
            if all(r.get(model) is not None for model in challengers):
                for model in challengers:
                    moves[side, "common_"+model, -side*r[model]>0].append(outcome)
            if all(r.get(model) is not None for model in incremental):
                for model in incremental:
                    moves[side,"increment_"+model,-side*r[model]>0].append(outcome)
        for side,v in qty.items():
            if v is None:
                stats['unknown_ordinary'] += 1
                continue
            value = side*(r['mid']+r['y']-top[int(side<0)])
            observation = (float(v), r['y'], r['mid'], value, side, r['x'])
            volumes[side,'all'].append(observation)
            if all(r.get(model) is not None for model in incremental):
                for model in incremental:
                    volumes[side,model].append((*observation[:-1], r[model]))
            if top[1]-top[0] == 1:
                volumes[side,'one_tick'].append(observation)
    def panel(side, model):
        yes, no = [adverse(moves[side,model,w]) for w in (True,False)]
        hits = yes.get("persistent_n",0)
        positives = hits + no.get("persistent_n",0)
        n = yes["n"] + no["n"]
        return dict(warned=yes, other=no, recall=hits/positives if positives else None,
                    warning_share=yes["n"]/n if n else None,
                    persistent_base_rate=positives/n if n else None)
    return dict(coverage=stats, **{
        name:dict(origin_price=volume(volumes[side,'all']),
                  one_tick=volume(volumes[side,'one_tick']),
                  incremental={m:dict(warnings=panel(side,"increment_"+m),
                                      volume=volume(volumes[side,m])) for m in incremental},
                  paired_warnings={m:panel(side,m) for m in ('M2','M3')},
                  common_warnings={m:panel(side,"common_"+m) for m in challengers},
                  **panel(side,'all'))
        for name,side in [('bid',1),('ask',-1)]})


if __name__ == '__main__':
    parser = ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=Path)
    parser.add_argument('--max-ms',type=int)
    args = parser.parse_args()
    labels, *other = load(args.directory)
    if args.max_ms is not None:
        labels = [r for r in labels if r['end_ns']-r['start_ns'] <= args.max_ms*MS]
    print(json.dumps(study(labels,*other), allow_nan=False))

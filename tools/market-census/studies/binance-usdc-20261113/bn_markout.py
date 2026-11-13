#!/usr/bin/env python3 -I
"""Maker-fill markout on recorded Binance USDC perps (bookTicker + aggTrade).
A resting buy at the best bid is 'touched' by a seller-initiated aggTrade at that price;
'cleared' means the trade price went below the prevailing bid or the bid moved down within 100ms after
(back-of-queue fill proxy). Markout = signed (mid(T+h) - fill price) in bp, maker fee 0."""
import gzip, json, sys, bisect, collections
bn, bnm = sys.argv[1], sys.argv[2]
H = [0.1, 1, 5, 30, 60]
bt = collections.defaultdict(lambda: ([], [], []))  # T ms, bid, ask
for line in gzip.open(bn, 'rt'):
    if '@bookTicker' not in line: continue
    d = json.loads(line)['r']['data']
    t, b, a = bt[d['s']]
    T = d['T']
    if t and T < t[-1]: continue
    t.append(T); b.append(float(d['b'])); a.append(float(d['a']))
tr = collections.defaultdict(list)
for line in gzip.open(bnm, 'rt'):
    if '@aggTrade' not in line: continue
    d = json.loads(line)['r']['data']
    tr[d['s']].append((d['T'], float(d['p']), float(d['q']), d['m']))
print('symbol hours spread_bp(time-avg) trades/min fills_touch | markout bp at h=' + ','.join(map(str, H)) + ' (touch) | (cleared) n | per-fill $ at 60s per $1k | touched $/min')
for s in sorted(bt):
    t, b, a = bt[s]
    if len(t) < 100: continue
    hrs = (t[-1] - t[0]) / 3.6e6
    sp = sum((a[i] - b[i]) / ((a[i] + b[i]) / 2) * 1e4 * (t[i + 1] - t[i]) for i in range(len(t) - 1)) / (t[-1] - t[0])
    def mid_at(T):
        i = bisect.bisect_right(t, T) - 1
        return None if i < 0 else (a[i] + b[i]) / 2, i
    acc = {k: [[0.0, 0.0] for _ in H] for k in ('touch', 'clear')}
    n = {'touch': 0, 'clear': 0}; notional = 0.0
    for (T, p, q, m) in tr[s]:
        i = bisect.bisect_left(t, T) - 1  # book strictly before trade
        if i < 0 or T + 60000 > t[-1]: continue
        side = 1 if m else -1  # m: buyer is maker -> our resting buy filled
        touch_px = b[i] if m else a[i]
        if (m and p > touch_px) or ((not m) and p < touch_px): continue  # inside/stale
        j = bisect.bisect_right(t, T + 100) - 1
        cleared = (b[j] < p) if m else (a[j] > p)
        for kind in (('touch', 'clear') if cleared else ('touch',)):
            n[kind] += 1
            for k, h in enumerate(H):
                jj = bisect.bisect_right(t, T + int(h * 1000)) - 1
                mo = side * ((a[jj] + b[jj]) / 2 - p) / p * 1e4
                acc[kind][k][0] += mo * q * p; acc[kind][k][1] += q * p
        notional += q * p
    f = lambda kind: ' '.join('%+.3f' % (x[0] / x[1] if x[1] else float('nan')) for x in acc[kind])
    print(s, '%.2f' % hrs, '%.3f' % sp, '%.0f' % (len(tr[s]) / hrs / 60), n['touch'], '|', f('touch'), '|', f('clear'), n['clear'], '| $%.0f/min' % (notional / hrs / 60))

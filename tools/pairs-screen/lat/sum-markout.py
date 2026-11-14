# Markout cells at decision-to-live latency 5/10/20 ms (vs 150 ms in step 1), maker 0.
import json, os
P = os.path.expanduser('~/Projects/kraken-census/study2/pairs')
SY = ['BTCUSDC','ETHUSDC','SOLUSDC','XRPUSDC','BNBUSDC','DOGEUSDC']
def pooled(e, lvl):
    cs = [c for c in e['from_price']['gate_cells'] if c['key']['level_ticks'] == lvl]
    n = sum(c['samples'] for c in cs)
    return n, [sum(c['samples'] * c['horizons'][h]['mean_bp'] for c in cs) / n for h in range(4)] if n else None
rows = []
for L in (150, 20, 10, 5):
    for s in SY:
        for q in ('front', 'back'):
            est_pos = passed = 0; best = None; jc = []; nfill = 0
            for sp in 'ab':
                k = f'{s}-{q}-{sp}'
                pre = f'{P}/markout/' if L == 150 else f'{P}/lat/markout/'
                o = k if L == 150 else f'L{L}-{k}'
                v = json.load(open(f'{pre}val-{o}-f0.json')); c = json.load(open(f'{pre}ctl-{o}.json'))
                est_pos += v['estimate_positive']; passed += v['estimate_and_control_positive']
                b = v['cells'][0]
                if best is None or b['estimate_worst_lower_bp'] > best['estimate_worst_lower_bp']: best = b
                n, m = pooled(c, 0); jc.append(m); nfill += n
            rows.append({'latency_ms': L, 'symbol': s, 'queue': q, 'estimate_positive': est_pos, 'passed': passed,
                         'best_lower_bp': best['estimate_worst_lower_bp'], 'best_ctl_mean_bp': best['control_mean_bp'],
                         'join_ctl_from_price_bp': [sum(x[h] for x in jc) / 2 for h in range(4)], 'join_ctl_fills': nfill})
json.dump(rows, open(f'{P}/lat/markout-summary.json', 'w'), indent=1)
for r in rows:
    print(f"L{r['latency_ms']:<3d} {r['symbol']:9s} {r['queue']:5s} estpos {r['estimate_positive']} pass {r['passed']} best lower {r['best_lower_bp']:+.2f} "
          f"join ctl 1/5/30/60s [{','.join('%+.2f' % x for x in r['join_ctl_from_price_bp'])}] n {r['join_ctl_fills']}")

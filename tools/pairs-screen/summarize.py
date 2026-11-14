# Step-1 summary: per symbol/queue/span, from the markout estimate (estimate span),
# the control estimate (held-out hour) and markout-validate at maker 0/-0.5/-1 bp.
# from_price = edge against the order price (half spread + post-fill drift, mid-marked,
# no forced taker close); from_fill = post-fill drift of the mid from the fill-time mid.
import json, os, sys
P = os.path.expanduser('~/Projects/kraken-census/study2/pairs'); O = P + '/markout'
SY = ['BTCUSDC','ETHUSDC','SOLUSDC','XRPUSDC','BNBUSDC','DOGEUSDC']
MID = {'BTCUSDC':68300.0,'ETHUSDC':1920.0,'SOLUSDC':78.4,'XRPUSDC':1.012,'BNBUSDC':630.0,'DOGEUSDC':0.0643}
def pooled(est, measure, level):
    cells = [c for c in est[measure]['gate_cells'] if c['key']['level_ticks'] == level]
    n = sum(c['samples'] for c in cells)
    if not n: return n, None
    H = len(cells[0]['horizons'])
    return n, [sum(c['samples'] * c['horizons'][h]['mean_bp'] for c in cells) / n for h in range(H)]
def spread_share(est):
    cells = [c for c in est['from_price']['gate_cells'] if c['key']['level_ticks'] == 0]
    n = sum(c['samples'] for c in cells); one = sum(c['samples'] for c in cells if c['key']['spread_ticks'] == 1)
    return one / n if n else None
rows = []
for s in SY:
    for sp in 'ab':
        for q in ('front','back'):
            k = f'{s}-{q}-{sp}'
            try:
                e = json.load(open(f'{O}/est-{k}.json')); c = json.load(open(f'{O}/ctl-{k}.json'))
            except FileNotFoundError:
                continue
            r = {'key': k, 'symbol': s, 'span': sp, 'queue': q,
                 'est_sha256': json.load(open(f'{O}/val-{k}-f0.json'))['estimate_sha256'],
                 'ctl_sha256': json.load(open(f'{O}/val-{k}-f0.json'))['control_sha256'],
                 'inputs_est': [(i['sha256'], i['bytes']) for i in e['inputs']],
                 'inputs_ctl': [(i['sha256'], i['bytes']) for i in c['inputs']]}
            hours_e = (e['sampling']['last_t_ms'] - e['sampling']['first_t_ms']) / 3.6e6
            hours_c = (c['sampling']['last_t_ms'] - c['sampling']['first_t_ms']) / 3.6e6
            f = e['sampling']['fills']
            r['join_fills_per_h_est'] = (f.get('1:0', 0) + f.get('-1:0', 0)) / hours_e
            r['trades_per_h_est'] = e['sampling']['replay']['trades'] / hours_e
            r['hours'] = [round(hours_e, 3), round(hours_c, 3)]
            r['one_tick_share'] = spread_share(e)
            for lvl in (0, 1, -1):
                for nm, dd in (('est', e), ('ctl', c)):
                    n, fp = pooled(dd, 'from_price', lvl); _, ff = pooled(dd, 'from_fill', lvl)
                    r[f'L{lvl}_{nm}'] = {'n': n, 'from_price_bp': fp, 'from_fill_bp': ff,
                        'half_spread_bp': None if fp is None else fp[0] - ff[0]}
            for fee in (0, -500, -1000):
                v = json.load(open(f'{O}/val-{k}-f{fee}.json'))
                b = v['cells'][0] if v['cells'] else None
                r[f'val{fee}'] = {'estimate_positive': v['estimate_positive'],
                    'estimate_and_control_positive': v['estimate_and_control_positive'],
                    'estimate_and_control_lower_positive': v['estimate_and_control_lower_positive'],
                    'cells_with_bound': len(v['cells']),
                    'best': None if not b else {'key': b['key'], 'estimate_worst_lower_bp': b['estimate_worst_lower_bp'],
                        'estimate_mean_bp': b['estimate_mean_bp'], 'control_mean_bp': b['control_mean_bp'],
                        'control_samples': b['control_samples'], 'estimate_samples': b['estimate_samples']}}
            rows.append(r)
json.dump(rows, open(P + '/step1-summary.json', 'w'), indent=1)
fmt = lambda x: 'NA' if x is None else ('[' + ','.join(f'{y:+.2f}' for y in x) + ']' if isinstance(x, list) else f'{x:+.2f}')
for r in rows:
    v = r['val0']; b = v['best']
    print(f"{r['key']:22s} trades/h {r['trades_per_h_est']:7.0f} joinfills/h {r['join_fills_per_h_est']:6.0f} 1tick {r['one_tick_share']:.2f} "
          f"| join est from_price {fmt(r['L0_est']['from_price_bp'])} from_fill {fmt(r['L0_est']['from_fill_bp'])} half {fmt(r['L0_est']['half_spread_bp'])} "
          f"| ctl from_price {fmt(r['L0_ctl']['from_price_bp'])} "
          f"| pass0 {v['estimate_positive']}/{v['estimate_and_control_positive']} best lower {fmt(b and b['estimate_worst_lower_bp'])} ctl {fmt(b and b['control_mean_bp'])} "
          f"| -0.5bp {r['val-500']['estimate_positive']}/{r['val-500']['estimate_and_control_positive']} -1bp {r['val-1000']['estimate_positive']}/{r['val-1000']['estimate_and_control_positive']}")

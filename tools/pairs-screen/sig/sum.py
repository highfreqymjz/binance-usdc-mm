# Signal screen summary: cells passing (estimate lower > 0.1 bp at maker 0 and held-out mean > 0 at
# every horizon), best cell, and the held-out join/improve-level value by signal bin (pooled).
import json, os, glob, collections
P = os.path.expanduser('~/Projects/kraken-census/study2/pairs'); O = P + '/sig/out'
SIGS = ['q100','q500','f100','f500','tdev','t100','t500','f500tdev']
SY = ['BTCUSDC','ETHUSDC','SOLUSDC','XRPUSDC','BNBUSDC','DOGEUSDC']
rows = []
for g in SIGS:
    for s in SY:
        for q in ('front','back'):
            r = {'signal': g, 'symbol': s, 'queue': q, 'estimate_positive': 0, 'passed': 0, 'passed_lower': 0,
                 'passed_cells': [], 'best': None, 'bins': {}}
            ok = True
            for sp in 'ab':
                k = f'{g}-{s}-{q}-{sp}'
                try:
                    v = json.load(open(f'{O}/val-{k}.json')); c = json.load(open(f'{O}/ctl-{k}.json'))
                except FileNotFoundError:
                    ok = False; continue
                hrs = (c['sampling']['last_t_ms'] - c['sampling']['first_t_ms']) / 3.6e6
                r['estimate_positive'] += v['estimate_positive']; r['passed'] += v['estimate_and_control_positive']
                r['passed_lower'] += v['estimate_and_control_lower_positive']
                for x in v['cells']:
                    if x['estimate_positive'] and x['control_positive']:
                        r['passed_cells'].append({'span': sp, 'key': x['key'], 'est_lower_bp': x['estimate_worst_lower_bp'],
                            'ctl_mean_bp': x['control_mean_bp'], 'ctl_fills_per_h': x['control_samples'] / hrs,
                            'est_samples': x['estimate_samples']})
                b = v['cells'][0] if v['cells'] else None
                if b and (r['best'] is None or b['estimate_worst_lower_bp'] > r['best']['est_lower_bp']):
                    r['best'] = {'span': sp, 'key': b['key'], 'est_lower_bp': b['estimate_worst_lower_bp'], 'ctl_mean_bp': b['control_mean_bp'],
                                 'ctl_samples': b['control_samples']}
                # held-out value by signal bin, level 0 and 1, pooled over the other dimensions
                for cell in c['from_price']['scenario_cells']:
                    kk = cell['key']
                    if kk['level_ticks'] < 0: continue
                    sb = (kk['level_ticks'], kk.get('signal_bin'), kk.get('reference_bin'))
                    a = r['bins'].setdefault(str(sb), {'n': 0, 'sum': [0.0]*4, 'hours': 0.0})
                    a['n'] += cell['samples']
                    for h in range(4): a['sum'][h] += cell['samples'] * cell['horizons'][h]['mean_bp']
                for a in r['bins'].values(): pass
            if not ok and r['estimate_positive'] == 0 and not r['bins']: continue
            for a in r['bins'].values():
                a['mean_bp'] = [x / a['n'] for x in a['sum']] if a['n'] else None; del a['sum']
            rows.append(r)
json.dump(rows, open(P + '/sig/summary.json', 'w'), indent=1)
for r in rows:
    b = r['best']
    top = max(((k, a) for k, a in r['bins'].items() if a['n'] >= 200), key=lambda t: min(t[1]['mean_bp']), default=None)
    print(f"{r['signal']:8s} {r['symbol']:9s} {r['queue']:5s} estpos {r['estimate_positive']:2d} pass {r['passed']:2d} (lower {r['passed_lower']}) "
          f"best lower {b['est_lower_bp']:+.2f} ctl [{','.join('%+.2f'%x for x in b['ctl_mean_bp'])}] "
          f"| best bin(level,sig,ref) {top[0] if top else None} n {top[1]['n'] if top else 0} [{','.join('%+.2f'%x for x in top[1]['mean_bp']) if top else ''}]")
    for pc in r['passed_cells']:
        print('     PASS', pc)

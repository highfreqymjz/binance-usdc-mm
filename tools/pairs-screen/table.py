# Final per-symbol table from step1-summary.json and baseline-summary.json.
import json, os
P = os.path.expanduser('~/Projects/kraken-census/study2/pairs')
S = json.load(open(P + '/step1-summary.json')); B = json.load(open(P + '/baseline-summary.json'))
LOT = {'BTCUSDC':0.001,'ETHUSDC':0.001,'SOLUSDC':0.01,'XRPUSDC':0.1,'BNBUSDC':0.01,'DOGEUSDC':1.0}
MID = {'BTCUSDC':68300.0,'ETHUSDC':1920.0,'SOLUSDC':78.4,'XRPUSDC':1.012,'BNBUSDC':630.0,'DOGEUSDC':0.0643}
TICK = {'BTCUSDC':0.1,'ETHUSDC':0.01,'SOLUSDC':0.01,'XRPUSDC':0.0001,'BNBUSDC':0.01,'DOGEUSDC':0.00001}
out = []
for s in LOT:
    r = [x for x in S if x['symbol'] == s]
    b = [x for x in B if x['symbol'] == s and x['size'] == 'fixed1']
    row = {'symbol': s, 'tick_bp': TICK[s] / MID[s] * 1e4, 'half_spread_bp': TICK[s] / MID[s] * 1e4 / 2,
           'one_tick_share': min(x['one_tick_share'] for x in r), 'lot_usdc': LOT[s] * MID[s],
           'trades_per_h': [round(x['trades_per_h_est']) for x in r if x['queue'] == 'front']}
    for q in ('front', 'back'):
        rq = [x for x in r if x['queue'] == q]
        row[f'pass0_{q}'] = sum(x['val0']['estimate_and_control_positive'] for x in rq)
        row[f'est_pos0_{q}'] = sum(x['val0']['estimate_positive'] for x in rq)
        best = max(rq, key=lambda x: x['val0']['best']['estimate_worst_lower_bp'])
        row[f'best_{q}'] = {'span': best['span'], 'lower_bp': best['val0']['best']['estimate_worst_lower_bp'],
                            'ctl_mean_bp': best['val0']['best']['control_mean_bp'], 'key': best['val0']['best']['key']}
        row[f'pass_rebate05_{q}'] = sum(x['val-500']['estimate_and_control_positive'] for x in rq)
        row[f'pass_rebate1_{q}'] = sum(x['val-1000']['estimate_and_control_positive'] for x in rq)
        row[f'est_pos_rebate1_{q}'] = sum(x['val-1000']['estimate_positive'] for x in rq)
        # join-level realized value (held-out hours), mean over spans, per horizon 1/5/30/60 s
        row[f'join_ctl_from_price_{q}'] = [sum(x['L0_ctl']['from_price_bp'][h] for x in rq) / len(rq) for h in range(4)]
        row[f'join_ctl_from_fill_{q}'] = [sum(x['L0_ctl']['from_fill_bp'][h] for x in rq) / len(rq) for h in range(4)]
        bq = [x for x in b if x['queue'] == q]
        row[f'fixed_{q}'] = {h['hour']: {'net_per_h': h['net_per_h_usdc'], 'fills_per_h': h['maker_fills_per_h'],
            'per_fill_bp': h['per_fill_bp'], 'per_fill_usdc': h['per_fill_usdc'], 'wait_mean_s': h['exit_wait_mean_s'],
            'wait_median_s': h['exit_wait_median_s'], 'r05': h['rebate_0.5bp_per_h'], 'r1': h['rebate_1bp_per_h']} for h in bq}
    out.append(row)
json.dump(out, open(P + '/table.json', 'w'), indent=1)
f2 = lambda v: '[' + ','.join(f'{y:+.2f}' for y in v) + ']'
for o in out:
    print(f"\n{o['symbol']} tick {o['tick_bp']:.3f}bp half {o['half_spread_bp']:.3f}bp 1tick>={o['one_tick_share']:.2f} lot {o['lot_usdc']:.3f}USDC trades/h {o['trades_per_h']}")
    for q in ('front', 'back'):
        bb = o[f'best_{q}']; fx = o[f'fixed_{q}']
        print(f"  {q}: pass0 {o[f'pass0_{q}']} (estpos {o[f'est_pos0_{q}']}) best lower {bb['lower_bp']:+.2f} ctl {f2(bb['ctl_mean_bp'])} span {bb['span']} key {bb['key']}"
              f" | rebate .5 pass {o[f'pass_rebate05_{q}']} 1bp pass {o[f'pass_rebate1_{q}']} (estpos {o[f'est_pos_rebate1_{q}']})")
        print(f"     join ctl from_price {f2(o[f'join_ctl_from_price_{q}'])} from_fill {f2(o[f'join_ctl_from_fill_{q}'])}")
        for h, v in fx.items():
            print(f"     fixed {h}: net/h {v['net_per_h']:+.4f} fills/h {v['fills_per_h']:.0f} perfill {v['per_fill_bp']:+.3f}bp {v['per_fill_usdc']:+.2e}USDC wait {v['wait_mean_s']:.1f}/{v['wait_median_s']:.1f}s r.5 {v['r05']:+.4f} r1 {v['r1']:+.4f}")

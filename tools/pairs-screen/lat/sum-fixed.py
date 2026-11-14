# fixed_spread per fill (bp) and net per hour at place/cancel latency 5/10/20 ms vs 50 ms.
import json, os
P = os.path.expanduser('~/Projects/kraken-census/study2/pairs')
LOT = {'BTCUSDC':0.001,'ETHUSDC':0.001,'SOLUSDC':0.01,'XRPUSDC':0.1,'BNBUSDC':0.01,'DOGEUSDC':1.0}
MARK = {'06': {'BTCUSDC':68258.3,'ETHUSDC':1912.5,'BNBUSDC':627.5,'SOLUSDC':78.504,'XRPUSDC':1.01254,'DOGEUSDC':0.06381},
        '00': {'BTCUSDC':68356.8,'ETHUSDC':1933.49,'BNBUSDC':631.75,'SOLUSDC':78.32,'XRPUSDC':1.012,'DOGEUSDC':0.064656}}
rows = []
for s in LOT:
    for h in ('06', '00'):
        for L in (50, 20, 10, 5):
            f = f'{P}/baseline/fixed1-{s}-{h}.json' if L == 50 else f'{P}/lat/out/fixed1-L{L}-{s}-{h}.json'
            d = json.load(open(f)); r = d['report']; hrs = r['seconds_replayed'] / 3600
            for x in r['runs']:
                if x['strategy'] != 'fixed_spread': continue
                n = x['volume_lots'] * LOT[s] * MARK[h][s]
                rows.append({'symbol': s, 'hour': h, 'latency_ms': L, 'queue': x['queue'], 'fills_per_h': x['maker_fills'] / hrs,
                    'net_per_h': x['net_usdc'] / hrs, 'per_fill_bp': x['net_before_close_usdc'] / n * 1e4 if n else None,
                    'per_fill_usdc': x['net_before_close_usdc'] / x['maker_fills'] if x['maker_fills'] else None,
                    'rejected_posts': x['rejected_posts'], 'commands': x['commands'], 'inputs': [i['sha256'] for i in d['inputs']]})
json.dump(rows, open(f'{P}/lat/fixed-summary.json', 'w'), indent=1)
for s in LOT:
    for q in ('front', 'back'):
        line = f'{s:9s} {q:5s}'
        for h in ('06', '00'):
            for L in (50, 20, 10, 5):
                r = [x for x in rows if x['symbol'] == s and x['hour'] == h and x['latency_ms'] == L and x['queue'] == q][0]
                line += f" | {h} L{L:<2d} {r['per_fill_bp']:+.2f}bp {r['fills_per_h']:5.0f}/h {r['net_per_h']:+.4f}"
        print(line)

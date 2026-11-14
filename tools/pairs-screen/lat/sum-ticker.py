# fixed_spread (depth touch) vs fixed_spread_ticker (bookTicker touch), trades re-timed to
# exchange time + 2.4 ms, 1 lot, latency L ms: per fill bp, net per hour, paired difference.
import json, os, glob
P = os.path.expanduser('~/Projects/kraken-census/study2/pairs')
LOT = {'BTCUSDC':0.001,'ETHUSDC':0.001,'SOLUSDC':0.01,'XRPUSDC':0.1,'BNBUSDC':0.01,'DOGEUSDC':1.0}
MARK = {'06': {'BTCUSDC':68258.3,'ETHUSDC':1912.5,'BNBUSDC':627.5,'SOLUSDC':78.504,'XRPUSDC':1.01254,'DOGEUSDC':0.06381},
        '00': {'BTCUSDC':68356.8,'ETHUSDC':1933.49,'BNBUSDC':631.75,'SOLUSDC':78.32,'XRPUSDC':1.012,'DOGEUSDC':0.064656}}
rows = []
for s in LOT:
    for h in ('06', '00'):
        for L in (50, 20, 10, 5):
            f = f'{P}/lat/tout/rt-L{L}-{s}-{h}.json'
            if not os.path.exists(f): continue
            d = json.load(open(f)); r = d['report']; hrs = r['seconds_replayed'] / 3600
            pr = {(p['a'], p['b'], p['queue']): p for p in r['paired']}
            for x in r['runs']:
                if not x['strategy'].startswith('fixed'): continue
                n = x['volume_lots'] * LOT[s] * MARK[h][s]
                p = pr.get((x['strategy'], 'no_trade', x['queue']))
                rows.append({'symbol': s, 'hour': h, 'latency_ms': L, 'strategy': x['strategy'], 'queue': x['queue'],
                    'fills_per_h': x['maker_fills'] / hrs, 'net_per_h': x['net_usdc'] / hrs,
                    'per_fill_bp': x['net_before_close_usdc'] / n * 1e4 if n else None,
                    'rejected_posts': x['rejected_posts'], 'commands': x['commands'],
                    'vs_no_trade_95': p and p['per_hour_95'],
                    'retimed': r['reader']['lines'].get('bm:retimed_trades'), 'refused': r['market_refused'],
                    'inputs': [i['sha256'] for i in d['inputs']]})
json.dump(rows, open(f'{P}/lat/ticker-summary.json', 'w'), indent=1)
for s in LOT:
    for st in ('fixed_spread', 'fixed_spread_ticker'):
        for q in ('front', 'back'):
            line = f'{s:9s} {st:19s} {q:5s}'
            for h in ('06', '00'):
                for L in (50, 20, 10, 5):
                    r = [x for x in rows if x['symbol'] == s and x['hour'] == h and x['latency_ms'] == L and x['queue'] == q and x['strategy'] == st]
                    if r: r = r[0]; line += f" | {h} L{L:<2d} {r['per_fill_bp'] if r['per_fill_bp'] is None else round(r['per_fill_bp'],2):>5} {r['fills_per_h']:5.0f}/h {r['net_per_h']:+.4f}"
            print(line)
pos = [x for x in rows if x['net_per_h'] > 0]
print('positive runs:', [(x['symbol'], x['hour'], x['latency_ms'], x['strategy'], x['queue'], round(x['net_per_h'], 4), x['vs_no_trade_95']) for x in pos])

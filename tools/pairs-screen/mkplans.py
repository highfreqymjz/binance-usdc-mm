# Plans per symbol: the SOLUSDC plan (p12sol/final/plan-back.json) with the
# symbol, tick, lot and units changed; order and volume bins scaled to the
# same notional as SOLUSDC (1 SOL ~ 78 USDC = 100 lots).
import json, os, copy, sys
base = json.load(open(os.path.expanduser('~/Projects/kraken-census/study2/p12sol/final/plan-back.json')))
# symbol: tick, lot, price_decimals, quantity_decimals, mid (rules.txt, bnm markPrice)
R = {
 'BTCUSDC':  (0.1,     0.001, 1, 3, 68300.0),
 'ETHUSDC':  (0.01,    0.001, 2, 3, 1920.0),
 'SOLUSDC':  (0.01,    0.01,  4, 2, 78.4),
 'XRPUSDC':  (0.0001,  0.1,   4, 1, 1.012),
 'BNBUSDC':  (0.01,    0.01,  3, 2, 630.0),
 'DOGEUSDC': (0.00001, 1.0,   6, 0, 0.0643),
}
SPANS = {'a': (None, 1794549600000), 'b': (None, 1794614400000)}  # estimate until = holdout start
out = os.path.expanduser('~/Projects/kraken-census/study2/pairs/plans'); os.makedirs(out, exist_ok=True)
for s, (tick, lot, pd, qd, mid) in R.items():
    n = 100.0 if s == 'SOLUSDC' else max(1.0, round(78.4 / (mid * lot)))
    for q in ('front', 'back'):
        for span, (_, cut) in SPANS.items():
            for role in ('est', 'ctl'):
                p = copy.deepcopy(base); sm = p['sampling']
                sm.update(symbol=s, tick=tick, lot=lot, order_lots=n, queue=q,
                          close_quantities=[lot])
                sm['horizons_s'] = p['options']['horizons_s'] = [1.0, 5.0, 30.0, 60.0]  # coordinator: add 30 s
                sm['bins']['volume_lots'] = [n, 10 * n, 100 * n]
                sm['units'] = {'price_decimals': pd, 'quantity_decimals': qd,
                               'tick': round(tick * 10**pd), 'lot': round(lot * 10**qd)}
                sm.pop('until_ms', None); sm.pop('from_ms', None)
                sm['until_ms' if role == 'est' else 'from_ms'] = cut
                json.dump(p, open(f'{out}/{s}-{q}-{span}-{role}.json', 'w'), indent=1)
    print(s, 'order_lots', n, 'notional', round(n * lot * mid, 2), 'tick_bp', round(tick / mid * 1e4, 3))

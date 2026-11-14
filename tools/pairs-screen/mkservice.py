# Sim-replay service per symbol: p12sol/service-SOLUSDC.json with the
# instrument, symbol and units (rules.txt) changed; min_price = one tick.
import json, os, copy
base = json.load(open(os.path.expanduser('~/Projects/kraken-census/study2/p12sol/service-SOLUSDC.json')))
U = {'BTCUSDC': (1, 3, 1, 1), 'ETHUSDC': (2, 3, 1, 1), 'SOLUSDC': (4, 2, 100, 1),
     'XRPUSDC': (4, 1, 1, 1), 'BNBUSDC': (3, 2, 10, 1), 'DOGEUSDC': (6, 0, 10, 1)}
out = os.path.expanduser('~/Projects/kraken-census/study2/pairs/service'); os.makedirs(out, exist_ok=True)
for s, (pd, qd, t, l) in U.items():
    v = copy.deepcopy(base)
    for c in (v['binding']['contract'], v['core']['contract']):
        c['identity']['instrument'] = s; c['limits']['symbol'] = s
        c['limits']['units'] = {'price_decimals': pd, 'quantity_decimals': qd, 'tick': t, 'lot': l}
        c['limits']['min_price'] = t
    json.dump(v, open(f'{out}/service-{s}.json', 'w'), indent=1)

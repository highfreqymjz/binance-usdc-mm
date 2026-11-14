# Infer price tick and quantity lot per symbol from Binance recordings:
# decimals of the printed strings and the GCD of the atom values.
import sys, json, gzip, math
from collections import defaultdict
dec_p = defaultdict(set); dec_q = defaultdict(set)
g_p = defaultdict(int); g_q = defaultdict(int); lo=defaultdict(lambda:1e18); hi=defaultdict(float)
def atoms(s):
    i, _, f = s.partition('.'); return len(f), int(i + f)
for path in sys.argv[1:]:
    n = 0
    with gzip.open(path, 'rt') as fh:
        for line in fh:
            n += 1
            if n > 3_000_000: break
            d = (json.loads(line).get('r') or {}).get('data') or {}
            s = d.get('s'); e = d.get('e')
            if not s: continue
            pairs = []
            if e == 'depthUpdate': pairs = d['b'] + d['a']
            elif e == 'aggTrade': pairs = [[d['p'], d['q']]]
            for p, q in pairs:
                dp, ap = atoms(p); dq, aq = atoms(q)
                dec_p[s].add(dp); dec_q[s].add(dq)
                if ap: g_p[s] = math.gcd(g_p[s], ap); lo[s]=min(lo[s],ap/10**dp); hi[s]=max(hi[s],ap/10**dp)
                if aq: g_q[s] = math.gcd(g_q[s], aq)
for s in sorted(dec_p):
    dp = max(dec_p[s]); dq = max(dec_q[s])
    print(json.dumps({"symbol": s, "price_decimals": sorted(dec_p[s]), "quantity_decimals": sorted(dec_q[s]),
        "tick": g_p[s] / 10**dp, "lot": g_q[s] / 10**dq, "price_lo": lo[s], "price_hi": hi[s]}))

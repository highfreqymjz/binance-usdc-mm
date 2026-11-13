import gzip, json, sys, math, collections
from fractions import Fraction
f = sys.argv[1]
pdec = collections.defaultdict(set); qdec = collections.defaultdict(set)
pg = {}; qg = {}
def dec(s): return len(s.split('.')[1]) if '.' in s else 0
n=0
for line in gzip.open(f,'rt'):
    n+=1
    if n>600000: break
    if 'depthUpdate' not in line and 'snapshot' not in line: continue
    d=json.loads(line)
    if 'mk' in d:
        if d['mk']!='snapshot': continue
        b=json.loads(d['body']); s=d['s']; lv=b['bids']+b['asks']
    else:
        x=d['r']['data']; s=x['s']; lv=x['b']+x['a']
    for p,q in lv:
        pdec[s].add(dec(p)); qdec[s].add(dec(q))
        P=Fraction(p); Q=Fraction(q)
        pg[s]=P if s not in pg else Fraction(math.gcd(pg[s].numerator*P.denominator, P.numerator*pg[s].denominator), pg[s].denominator*P.denominator)
        if Q>0: qg[s]=Q if s not in qg else Fraction(math.gcd(qg[s].numerator*Q.denominator, Q.numerator*qg[s].denominator), qg[s].denominator*Q.denominator)
for s in sorted(pg): print(s, 'price_dec',pdec[s],'tick',float(pg[s]),'qty_dec',qdec[s],'lot',float(qg[s]))

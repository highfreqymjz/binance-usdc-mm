import json
from pathlib import Path
from collections import Counter
docs=sorted([(p.stem,json.loads(p.read_text())) for p in Path(__file__).parent.glob('*.json')],key=lambda r:r[1]['first'])
assert all(a['last']<b['first'] for (_,a),(_,b) in zip(docs,docs[1:]))
def total(seq):
    a=Counter()
    for b in seq:a.update(b)
    return a
print('minutes',sum(v['last']-v['first'] for _,v in docs)/60e9)
print(total({k:i for k,i in v['diag'].items() if k!='max_min_lots'} for _,v in docs))
q=max(v['diag']['max_min_lots'] for _,v in docs)
print('minimum common',q)
def value(xs,n):
    a=b=0
    for x,y in xs:
        if x>=n:return b+(n-a)*(y-b)/(x-a)
        a,b=x,y
    return b
for key in sorted(set().union(*(v['stats'] for _,v in docs))):
    r=total(v['stats'].get(key,{}) for _,v in docs)
    print(key,dict(r))
    if key.startswith(('deep','inside')):continue
    for suffix in ['','_upper']:
        curves=[v['curves'].get(key+suffix,[]) for _,v in docs]
        levels={q}|{x for c in curves for x,y in c if x>=q}
        print(suffix,max((round(sum(value(c,n) for c in curves),5),n) for n in levels))
for name,v in docs:
    print(name,*[sum(v['stats'][side+'_'+rank][k] for side in ('ask','bid')) for rank in ('front','display') for k in ('gross','high')])

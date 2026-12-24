"""Post-study diagnostic. Match publication silence at observed BBO changes."""
from bisect import bisect_right
from pathlib import Path
import json
import sys
import numpy as np
if __package__:
    from .latent_study import data, calibration, MS, forecast, read
else:
    from latent_study import data, calibration, MS, forecast, read


def sample(root,origins=None):
    trades,book=data(root)
    low,high=calibration(root)
    seen=[x[0] for x in trades]
    tx=[x[1] for x in trades]
    for prev,(t,stamp,p,q) in zip(book,book[1:]):
        if origins is not None and t not in origins:
            continue
        j=bisect_right(seen,t)
        if not j or t+high>=tx[-1]:
            continue
        for s in (0,1):
            y=sum(v for _,_,side,_,v in trades[j:bisect_right(tx,t+low-MS)] if side==s)
            sign=2*s-1
            yield dict(origin=t,side=s,hidden=int(y>0),pending=float(y),shift=sign*(sum(p)-sum(prev[2])),
                       last=int(trades[j-1][2]==s),silence=t-seen[j-1],age=t-stamp,
                       depth=q[s],opposite=q[1-s])


def diagnose(prior,current,test):
    origins={(r['origin'],int(r['side'])):r for r in read(test)}
    train=list(sample(prior))
    rows=list(sample(current,{t for t,_ in origins}))
    if max(x['origin'] for x in train)>=min(x['origin'] for x in rows):
        raise ValueError('overlap')
    if len(rows)!=len(origins) or any(x['hidden']!=origins[x['origin'],x['side']]['hidden'] for x in rows):
        raise ValueError('different labels')
    result={}
    for cols in [('silence','last'),('silence','last','shift'),('silence','last','shift','age','depth','opposite')]:
        pairs=[]
        for s in (0,1):
            a,b=([x for x in seq if x['side']==s] for seq in (train,rows))
            pairs.extend(zip(b,forecast(a,b,cols,('hidden','pending')),strict=True))
        y,p,v,m=np.array([(r['hidden'],x['hidden'],r['pending'],x['pending']) for r,x in pairs]).T
        result['+'.join(cols)]=dict(n=len(y),actual=y.mean(),estimate=p.mean(),brier=np.mean((p-y)**2),mae=np.mean(abs(v-m)))
    return result


if __name__=='__main__':
    print(json.dumps(diagnose(*map(Path,sys.argv[1:])),indent=2))

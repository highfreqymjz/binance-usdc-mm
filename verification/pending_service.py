"""Offline forward audit of unobserved ordinary volume.

The frontier is a visible exchange ticker timestamp. Training delays use
the last ticker before each public print becomes visible to Core. There is
no assumption that a same-side trade necessarily serves our own level.
"""
from bisect import bisect_left, bisect_right
from itertools import islice
from collections import defaultdict
import json
import math
from pathlib import Path
import sys
import numpy as np
if __package__:
    from .continuous_cash import exact
else:
    from continuous_cash import exact


def tape(root):
    latest=None
    with (root/'wire10.tsv').open() as w, (root/'data10/stages.tsv').open() as stages:
        for line,stage in zip(w,islice(stages,2,None),strict=True):
            _,_,t,k,_,_,_,_,m,_,_,q=line.split()
            if k=='bookTicker':
                latest=int(t)
            elif k=='aggTrade' and latest is not None:
                yield int(stage.split()[4]),int(t),1-int(m),exact(q,1000),max(0,latest-int(t))


def train(root):
    # A trade is certainly older than the ticker only at a strictly
    # earlier timestamp. Complete delay cohorts before the observed end.
    raw=list(tape(root))
    stop=raw[-1][1]
    hist=[defaultdict(int),defaultdict(int)]
    first=raw[0][1]+raw[0][4]
    for _,tx,s,q,d in raw:
        if first<tx<stop:
            hist[s][d,q]+=1
    return hist


def pending(hist,age,rate):
    if age<0 or not math.isfinite(rate) or rate<0 or not hist:
        raise ValueError('unsupported exposure')
    scale=rate/(sum(hist.values())*1000)
    m0=m1=m2=0.
    for (d,q),n in hist.items():
        if q<=0:
            continue
        w=scale*n*min(d,age)
        m0+=w
        m1+=w*q
        m2+=w*q*q
    return (-math.expm1(-m0),m1,m2+m1*m1)


def strict_interior(times, i, tx):
    if not i or times[i-1]>=tx or tx>=times[-1]:
        return None
    last=times[i-1]
    a=bisect_right(times,last,lo=i)
    b=bisect_left(times,tx,lo=a)
    return tx-last-1,a,b


def reference(previous):
    # Frozen control at price changes. No grouping by a future duration.
    prints=list(tape(previous))
    times=[r[1] for r in prints]
    if times!=sorted(times):
        raise ValueError('nonmonotone training prints')
    i=0
    px=None
    samples=[]
    with (previous/'wire10.tsv').open() as f:
        for line in f:
            _,_,t,k,b,a,*_=line.split()
            if k=='aggTrade' and px is not None:
                i+=1
            if k!='bookTicker' or (b,a)==px:
                continue
            px=(b,a)
            interval=strict_interior(times,i,int(t))
            if interval is None:
                continue
            _,lo,hi=interval
            q=[0,0]
            for _,_,s,n,_ in prints[lo:hi]:
                q[s]+=n
            samples.append(q)
    if not samples:
        raise ValueError('empty prior')
    q=np.asarray(samples,float)
    return (q>0).mean(axis=0),q.mean(axis=0)


def audit(previous,current):
    laws=train(previous)
    base_p,base_q=reference(previous)
    prints=list(tape(current))
    receipts=[r[0] for r in prints]
    times=[r[1] for r in prints]
    if receipts!=sorted(receipts) or times!=sorted(times):
        raise ValueError('nonmonotone trade frontier')
    out=[[],[]]
    with (current/'data/conditional.jsonl').open() as f:
        next(f)
        for line in f:
            tx,_,start,_,result=json.loads(line)
            if 'Ok' not in result or tx>=times[-1]:
                continue
            # No later receipt is used by the prediction.
            i=bisect_left(receipts,start)
            interval=strict_interior(times,i,tx)
            if interval is None or (i<len(receipts) and receipts[i]==start):
                continue
            age,a,b=interval
            forecast=[pending(laws[s],age,rate) for s,rate in enumerate(result['Ok'][0])]
            # Only label strict interior prints. A tie at either end is
            # unidentified and is outside this estimand.
            for s,(prob,mean,second) in enumerate(forecast):
                q=sum(n for _,_,side,n,_ in prints[a:b] if side==s)
                out[s].append((q>0,q,prob,mean,second))
    def summary(s,rows):
        if not rows:
            raise ValueError('no supported pending labels')
        y,q,p,m,v=np.asarray(rows,dtype=float).T
        return dict(n=len(q),events=int(y.sum()),frequency=y.mean(),forecast=p.mean(),
                    prior_frequency=base_p[s],prior_lots=base_q[s],
                    prior_brier=((y-base_p[s])**2).mean(),
                    prior_volume_mse=((q-base_q[s])**2).mean(),
                    brier=((y-p)**2).mean(),zero_brier=(y*y).mean(),
                    lots=q.mean(),predicted_lots=m.mean(),volume_mse=((q-m)**2).mean(),
                    zero_volume_mse=(q*q).mean(),second=(q*q).mean(),predicted_second=v.mean())
    return [summary(s,r) for s,r in enumerate(out)]


if __name__=='__main__':
    print(json.dumps(audit(*map(Path,sys.argv[1:])),indent=2,allow_nan=False))

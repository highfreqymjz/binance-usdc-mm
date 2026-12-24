"""Stop at the next visible BBO price change. No interval selection or order simulation."""
from bisect import bisect_right
from collections import defaultdict
from decimal import Decimal
from pathlib import Path
from itertools import groupby
import csv
import json
import sys
import numpy as np
if __package__:
    from .joint_price import states
    from .study_comparison import packets
    from .study_adverse import ticks
    from .matching import MS, calibration
else:
    from joint_price import states
    from study_comparison import packets
    from study_adverse import ticks
    from matching import MS, calibration


def score(model, state, beta, start, stream, baseline):
    """Composite count log score gain vs the historical rate; simultaneous
    changes share the pre-packet intensity. Includes survival to the stop."""
    mu,a,_=model
    decay=np.repeat(beta,len(mu))
    z=state.copy()
    gain=np.zeros_like(mu)
    for stamp,group in groupby(stream,key=lambda item:item[0]):
        count=sum((v for _,v,_ in group),np.zeros_like(mu))
        dt=(stamp-start)*1e-9
        if dt<0:
            raise ValueError('clock regressed')
        gain+=(baseline-mu)*dt-a@(z*(-np.expm1(-decay*dt))/decay)
        z*=np.exp(-decay*dt)
        rate=mu+a@z
        mask=count>0
        if np.any(rate[mask]<=0) or np.any(baseline[mask]<=0):
            raise ValueError('zero intensity on observed support')
        gain[mask]+=count[mask]*np.log(rate[mask]/baseline[mask])
        z+=decay*np.tile(count,len(beta))
        start=stamp
    return gain


def study(root):
    with (root/'report10').open() as f:
        first=next(r for r in map(json.loads,f) if r.get('installed') and r.get('beta_per_second'))
    beta=np.array(first['beta_per_second'])
    with (root/'wire10.tsv').open() as w,(root/'data10/visibility.tsv').open() as tape:
        events=list(packets(w,tape))
    _,hi=calibration(root)
    book=None
    changes=[]
    trades=[]
    with (root/'wire10.tsv').open() as f:
        for i,(line,(now,_,_)) in enumerate(zip(f,events,strict=True)):
            _,_,tx,k,b,a,B,A,m,p,q,nq=line.split()
            tx=int(tx)*MS
            if k=='bookTicker':
                prices=ticks(a),ticks(b)
                if book and prices!=book and now>=first['as_of_ns']:
                    changes.append((i,now,tx,prices,(Decimal(A),Decimal(B))))
                book=prices
            if k=='aggTrade':
                if nq=='-' or Decimal(nq)<0 or Decimal(nq)>Decimal(q):
                    raise ValueError('unidentified ordinary size')
                trades.append((tx,now,int(m),ticks(p),Decimal(nq)))
    stamps=[t[0] for t in trades]
    if stamps!=sorted(stamps) or not stamps:
        raise ValueError('invalid trade tape')
    times=[e[0] for e in events]
    prefix=np.cumsum([e[1] for e in events],axis=0)
    diag=defaultdict(int)
    stream=states(events,(e[1] for e in changes[:-1]),beta,diag)
    rows=[]
    scored=0
    gain=np.zeros(8)
    counts=np.zeros(8)
    for left,right,(model,_,state) in zip(changes[:-1],changes[1:],stream,strict=True):
        i,t,_,prices,depth=left
        j,end,stop,new,_=right
        if times[i+1]==t or (j+1<len(times) and times[j+1]==end):
            diag['visible_tie']+=1
            continue
        if model is None:
            continue
        baseline=(prefix[i]-prefix[0])/((t-times[0])*1e-9)
        gain+=score(model,state,beta,t,events[i+1:j+1],baseline)
        scored+=1
        counts+=prefix[j]-prefix[i]
        # Exchange-time ordering is used for labels only. A change already
        # matched by the decision cannot represent a future opportunity.
        if stop<=t+hi or stop>=stamps[-1]:
            diag['stale' if stop<=t+hi else 'censored']+=1
            continue
        prints=trades[bisect_right(stamps,t+hi):bisect_right(stamps,stop)]
        mid=sum(prices)/2
        final=sum(new)/2
        rate=model[0]+model[1]@state
        for s,price in enumerate(prices):
            eligible=[(u,v) for u,seen,side,p,v in prints if side==s and p==price and seen>t]
            strict=sum((v for u,v in eligible if u<stop),Decimal(0))
            inclusive=sum((v for _,v in eligible),Decimal(0))
            sign=2*s-1
            rows.append(dict(origin=t,stop=end,side=s,elapsed_ms=(end-t)/MS,
                             width=sign*(mid-price),adverse=sign*(mid-final),
                             edge=sign*(final-price),trade_intensity=rate[4+s],
                             touch=inclusive>0,strict=strict>depth[s],inclusive=inclusive>depth[s]))
    report=dict(scored=scored,price_changes=len(changes),excluded=dict(diag),counts=counts.tolist(),
                gain_nats=gain.tolist(),gain_per_mark=float(gain.sum()/counts.sum()) if counts.sum() else None)
    if rows:
        report['elapsed_ms']=np.percentile([r['elapsed_ms'] for r in rows],[0,50,95,100]).tolist()
    for k in ('all','touch','strict','inclusive'):
        subset=[r for r in rows if k=='all' or r[k]]
        report[k]=dict(n=len(subset),**{name:float(np.mean([r[name] for r in subset])) if subset else None
                                       for name in ('width','adverse','edge')})
    return rows,report


if __name__=='__main__':
    rows,report=study(Path(sys.argv[1]))
    with Path(sys.argv[2]).open('w') as f:
        if rows:
            w=csv.DictWriter(f,fieldnames=list(rows[0]))
            w.writeheader()
            w.writerows(rows)
    print(json.dumps(report,indent=2,allow_nan=False))

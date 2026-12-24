"""Receipt-time decisions and matched frame timing. No trading dependencies."""
import json, sys
from collections import defaultdict
from pathlib import Path
from itertools import islice
import numpy as np
if __package__:
    from .matching import latency, MS
else:
    from matching import latency, MS


def quant(x):
    return np.percentile(x,[50,95,99,100]).tolist() if len(x) else None


def audit(root):
    report=latency(root)
    if report['aggregate_id_gaps']:
        raise ValueError('missing aggregates')
    stages=defaultdict(list)
    moves=[]
    multi=leads=0
    last_trade=last_quote=None
    prior=None
    gaps=miss=mixed=levels=0
    with (root/'wire10.tsv').open() as wire,(root/'data10/visibility.tsv').open() as vis, (root/'data10/stages.tsv').open() as trace,(root/'stream.jsonl').open() as raw:
        next(trace)
        prev=int(next(trace).split()[5])
        for i,(r,v,t,j) in enumerate(zip(wire,islice(vis,2,None),trace,raw,strict=True)):
            m,w,tx,k,b,a,*_=r.split()
            now,d,u,c,z,seq,bid,ask,ok=map(int,t.split())
            _,seen,wall,*_=map(int,v.split())
            if seen!=now or bid>=ask or not now<=d<=u<=c<=z:
                raise ValueError('invalid stage')
            miss+=1-ok
            obj=json.loads(j)['data']
            if k=='depthUpdate':
                gaps+=int(obj['pu']!=prev or seq!=obj['u'])
                prev=obj['u']
                for side in 'ba':
                    p=[float(l[0]) for l in obj[side]]
                    levels+=len(p)
                    mixed+=int(p!=sorted(p) and p!=sorted(p,reverse=True))
            if k=='aggTrade':
                multi+=int(last_trade==int(tx))
                last_trade=int(tx)
            if k=='bookTicker':
                leads+=int(last_trade is not None and last_trade>int(tx) and last_quote==int(tx) and prior!=(b,a))
                last_quote=int(tx)
            stages[k].append([(obj['E']-int(tx))*1000,(int(w)-obj['E']*MS)/1000,
                              (wall-int(w))/1000,(d-now)/1000,(u-d)/1000,(c-u)/1000,
                              (z-c)/1000,(z-now)/1000,(z-now+wall-int(w))/1000])
            if k=='bookTicker' and prior!=(b,a):
                moves.append((i,int(m),int(w),int(tx)*MS))
                prior=b,a
    report.update(sequence_errors=gaps,uncovered=miss,mixed_sides=mixed,changed=levels,
                  stages_us={k:dict(n=len(x),**dict(zip('publish transit ingress decode apply commit lifecycle total receipt_done'.split(),
                              map(quant,zip(*x)),strict=True))) for k,x in stages.items()})
    # For markPrice T is the next funding time. No matching delay exists.
    if 'markPriceUpdate' in stages:
        del report['stages_us']['markPriceUpdate']['publish']
    report.update(adjacent_equal_trade_ms=multi,trade_leading_quote_revisions=leads)
    with (root/'decisions.tsv').open() as f:
        decisions={int(i):(int(m),int(start),int(end),np.array(list(map(float,p))).reshape(2,5))
                   for i,m,start,end,*p in map(str.split,f)}
    out=[]
    for (i,m,w,_),(_,n,_,stop) in zip(moves,moves[1:]):
        if i not in decisions:
            continue
        origin,start,end,p=decisions[i]
        if origin!=m or not m<=start<=end:
            raise ValueError('decision receipt mismatch')
        out.append((n-m,max(0,n-end),end-start,end-m,stop<=w+end-m+report['offset_ns'][1],p))
    durations,alive,calc,lag,stale,probs=map(np.array,zip(*out))
    strict,inc=probs[:,:,3]>0,probs[:,:,4]>0
    report['online']=dict(recorded=len(decisions),closed=len(out),moves=len(moves),obsolete=int(sum(alive==0)),
                          native_stale=int(stale.sum()),calc_us=quant(calc/1000),lag_us=quant(lag/1000),
                          **{k:dict(sides=v.sum(axis=0).tolist(),either=int(v.any(axis=1).sum()),
                                    both=int(v.all(axis=1).sum()),either_time=float(alive@v.any(axis=1)/durations.sum()),
                                    both_time=float(alive@v.all(axis=1)/durations.sum()))
                             for k,v in [('strict',strict),('inclusive',inc),('both_rules',strict&inc)]})
    return report


if __name__=='__main__':
    print(json.dumps(audit(Path(sys.argv[1])),indent=2,allow_nan=False))

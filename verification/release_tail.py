"""Partially identified turnover times. No assumption on censoring beyond follow-up."""
from bisect import bisect_left, bisect_right
from collections import defaultdict
import csv
from decimal import Decimal
import json
from pathlib import Path
import sys
if __package__:
    from .study_adverse import ticks
    from .study_queue import save
    from .matching import MS
else:
    from study_adverse import ticks
    from study_queue import save
    from matching import MS


def support(samples):
    """Ordered pairs (time to event or censoring in ms, event observed).
    Exact identification interval for F(t) at each distinct observed endpoint.
    Right-censored at c means T>c. Include the jump immediately beyond c.
    """
    counts=defaultdict(lambda:[0,0])
    for t,hit in samples:
        if t<0:
            raise ValueError('negative time')
        counts[t][int(hit)]+=1
    if not counts:
        raise ValueError('empty population')
    n=len(samples)
    lo=hi=0
    for t,(lost,hit) in sorted(counts.items()):
        lo+=hit
        hi+=hit
        yield dict(ms=t,confirmed=hit,censored=lost,lower=lo/n,upper_at=hi/n,
                   upper_right=(hi+lost)/n)
        hi+=lost


def duration_bounds(samples):
    if not samples:
        return None
    minimum=sum(t for t,_ in samples)/len(samples)
    n=len(samples)
    events=sum(x for _,x in samples)
    curve=list(support(samples))
    return dict(n=n,events=events,censored=n-events,mean_lower_ms=minimum,
                mean_upper_ms=minimum if n==events else None,
                median_lower_ms=next(r['ms'] for r in curve if r['upper_right']>=.5),
                median_upper_ms=next((r['ms'] for r in curve if r['lower']>=.5),None))


def tape(root):
    index=defaultdict(list)
    end=None
    with (root/'wire10.tsv').open() as f:
        for line in f:
            _,_,tx,kind,_,_,_,_,s,p,_,nq=line.split()
            if kind!='aggTrade':
                continue
            time=int(tx)*MS
            if end is not None and time<end:
                raise ValueError('nonmonotone aggregate trade time')
            end=time
            if nq=='-':
                raise ValueError('unidentified public volume')
            qty=Decimal(nq)
            if not qty.is_finite() or qty<0:
                raise ValueError('invalid volume')
            index[int(s),ticks(p)].append((time,qty))
    paths={}
    for key,prints in index.items():
        times=[]
        cum=[Decimal(0)]
        for time,qty in prints:
            times.append(time)
            cum.append(cum[-1]+qty)
        paths[key]=(times,cum)
    return end,paths


def first(path,start,end,goal):
    """Exact inclusive volume threshold. Repeated stamps share one time."""
    if goal<=0 or end<start:
        raise ValueError('invalid release query')
    if path is not None:
        times,cum=path
        base=bisect_right(times,start)
        stop=bisect_left(cum,cum[base]+goal,lo=base+1)
        if stop<len(cum) and times[stop-1]<=end:
            return (times[stop-1]-start)/MS, True
    return (end-start)/MS,False


def release(root,output):
    end,paths=tape(root)
    observations=[]
    with (output/'1000.csv').open() as f:
        for r in csv.DictReader(f):
            t=int(r['start'])
            side=int(r['side'])
            price=int(r['native_price'])
            q=Decimal(r['depth'])
            path=paths.get((side,price))
            if t>=end:
                continue
            item=dict(start=t,side=side,price=price,depth=q)
            # Same inventory q = displayed depth, compare two endpoints of
            # a possible starting rank [0,Q], excluding cancellations.
            for name,ahead in [('front',0),('back',q)]:
                delay,event=first(path,t,end,ahead+q)
                item[name+'_ms']=delay
                item[name+'_hit']=int(event)
            observations.append(item)
    save(output/'release.csv',observations)
    summary={}
    for side in ('both','ask','bid'):
        sub=[r for r in observations if side=='both' or r['side']==int(side=='bid')]
        for name in ('front','back'):
            pairs=[(r[name+'_ms'],r[name+'_hit']) for r in sub]
            summary[side+'_'+name]=duration_bounds(pairs)
            if pairs:
                save(output/f'survival_{side}_{name}.csv',list(support(pairs)))
    (output/'release.json').write_text(json.dumps(summary,indent=2))


if __name__=='__main__':
    release(*map(Path,sys.argv[1:]))

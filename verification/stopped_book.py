"""Stop at the next visible BBO price change. No interval selection or order simulation."""
from bisect import bisect_right, bisect_left
from collections import defaultdict
from decimal import Decimal
from pathlib import Path
from itertools import groupby, islice
import csv
import json
import sys
import numpy as np
if __package__:
    from .joint_price import states
    from .study_comparison import packets
    from .study_adverse import ticks
    from .matching import MS, calibration, Matched
else:
    from joint_price import states
    from study_comparison import packets
    from study_adverse import ticks
    from matching import MS, calibration, Matched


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


def generation_service(changes,trades,upper):
    """Strict visible reverse service. A peer-only change keeps the rank."""
    if not trades:
        return []
    stamps=[row[0] for row in trades]
    if stamps!=sorted(stamps):
        raise ValueError('trade time regression')
    out=[]
    for s in (0,1):
        opened=None
        for _,now,tx,px,depth in changes:
            if opened is not None:
                origin,start,price,remaining=opened
                if px[s]==price:
                    continue
                left=bisect_right(stamps,max(start,origin+upper))
                for idx in range(left,bisect_left(stamps,tx,lo=left)):
                    u,seen,side,p,v=trades[idx]
                    if side!=s or p!=price or seen<=origin:
                        continue
                    consumed=min(remaining,v)
                    remaining-=consumed
                    lots=(v-consumed)*1000
                    if lots!=int(lots) or lots<0:
                        raise ValueError('invalid service quantum')
                    if lots:
                        out.append(dict(side=s,origin=origin,price_ticks=price,
                                        excess_lots=int(lots),excess_seen=seen))
            opened=(now,tx,px[s],depth[s])
    return out


def pair_exits(rows, service):
    """Condition each origin independently on public strict excess.
    Only later BBO spells observed after publication can serve inventory.
    Do not impute cash for right-censored exposure.
    """
    by_side = [[r for r in service if r['side']==s] for s in (0,1)]
    for row in rows:
        row.update(exit_ticks=None,exit_duration_ms=None,exit_fraction=None,exit_generations=None,
                   exit_seen=None,exit_area_lot2_seconds=None)
        if not row['strict']:
            continue
        opposite=by_side[1-row['side']]
        start=max(row['stop'],row['excess_seen'])
        left=total=row['excess_lots']
        if total<=0:
            raise ValueError('empty strict excess')
        cash=generations=area=0
        last_origin=None
        last=row["excess_seen"]
        idx=bisect_right(opposite,start,key=lambda r:r['origin'])
        for leg in islice(opposite,idx,None):
            v=min(left,leg['excess_lots'])
            cash+=v*(2*row['side']-1)*(leg['price_ticks']-row['price_ticks'])
            seen=leg['excess_seen']
            if seen<last:
                raise ValueError('reverse publication order regressed')
            area+=left*left*(seen-last)
            last=seen
            left-=v
            generations+=leg["origin"]!=last_origin
            last_origin=leg["origin"]
            if not left:
                row.update(exit_ticks=cash/total,exit_duration_ms=(seen-row['excess_seen'])/MS,
                           exit_seen=seen,exit_area_lot2_seconds=area/1e9)
                break
        row.update(exit_fraction=(total-left)/total,exit_generations=generations)


def study(root):
    with (root/'report10').open() as f:
        first=next(r for r in map(json.loads,f) if r.get('installed') and r.get('beta_per_second'))
    beta=np.array(first['beta_per_second'])
    with (root/'wire10.tsv').open() as w,(root/'data10/visibility.tsv').open() as tape:
        events=list(packets(w,tape))
    with (root/'data10/stages.tsv').open() as stages:
        completed=[int(line.split()[4]) for line in islice(stages,2,None)]
    if len(completed)!=len(events) or any(a>b for a,b in zip(completed,completed[1:])):
        raise ValueError('invalid Core completion clock')
    events=[(done,v,jump) for done,(_,v,jump) in zip(completed,events,strict=True)]
    lo,hi=calibration(root)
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
    # Keep publication order in all predictors, native timestamps only in labels.
    visible=[None]*len(events)
    by_price=defaultdict(list)
    for u,seen,side,price,v in trades:
        idx=bisect_right(times,seen)-1
        if visible[idx] is not None:
            raise ValueError('trade visibility tie')
        visible[idx]=(side,price,v,u)
        by_price[side,price].append((u,v))
    matched=Matched(times,visible,[],beta,(lo,hi))
    published=[r[1] for r in trades]
    prefix=np.cumsum([e[1] for e in events],axis=0)
    diag=defaultdict(int)
    stream=states(events,(e[1] for e in changes[:-1]),beta,diag)
    rows=[]
    service=generation_service(changes,trades,hi)
    scored=0
    gain=np.zeros(8)
    counts=np.zeros(8)
    for left,right,(model,_,state) in zip(changes[:-1],changes[1:],stream,strict=True):
        i,t,book_tx,prices,depth=left
        j,end,stop,new,new_depth=right
        if times[i+1]==t or (j+1<len(times) and times[j+1]==end):
            diag['visible_tie']+=1
            continue
        if model is not None:
            baseline=(prefix[i]-prefix[0])/((t-times[0])*1e-9)
            gain+=score(model,state,beta,t,events[i+1:j+1],baseline)
            scored+=1
            counts+=prefix[j]-prefix[i]
        # Exchange-time ordering is used for labels only. A change already
        # matched by the decision cannot represent a future opportunity.
        if max(t+hi,stop)>=stamps[-1]:
            diag['censored']+=1
            continue
        prints=trades[bisect_right(stamps,t+hi):bisect_right(stamps,stop)]
        mid=sum(prices)/2
        final=sum(new)/2
        rate=None if model is None else model[0]+model[1]@state
        last=bisect_right(published,t)
        if not last or min(depth)<=0:
            diag['missing_history']+=1
            continue
        unseen=trades[last:bisect_right(stamps,t+lo-MS)]
        for s,price in enumerate(prices):
            eligible=[(u,v) for u,seen,side,p,v in prints if side==s and p==price and seen>t]
            strict=sum((v for u,v in eligible if u<stop),Decimal(0))
            inclusive=sum((v for _,v in eligible),Decimal(0))
            seen_excess=max((seen for u,seen,side,p,v in prints
                             if u<stop and side==s and p==price and seen>t and v>0),default=None)
            lots=max(Decimal(0),strict-depth[s])*1000
            if lots!=int(lots):
                raise ValueError('off-lattice ETH volume')
            if rate is None:
                continue
            sign=2*s-1
            pending=sum((v for _,_,direction,_,v in unseen if direction==s),Decimal(0))
            excess=max(inclusive-depth[s],Decimal(0))
            reverse_ms=reverse_observed=None
            # Opposite queue volume benchmark. Never treat it as own inventory.
            if excess>0:
                target=new_depth[1-s]+excess
                tape=by_price[1-s,new[1-s]]
                cut=max(end+hi,stop)
                if cut<stamps[-1]:
                    reverse_ms=(stamps[-1]-cut)/MS
                    reverse_observed=False
                    for u,v in tape[bisect_right(tape,cut,key=lambda x:x[0]):]:
                        target-=v
                        if target<=0:
                            reverse_ms=(u-cut)/MS
                            reverse_observed=True
                            break
            rows.append(dict(price_ticks=price,excess_lots=int(lots),excess_seen=seen_excess,stale=stop<=t+hi,depth=float(depth[s]),opposite=float(depth[1-s]),
                             age_ms=(t-book_tx)/MS,silence_ms=(t-published[last-1])/MS,
                             other_rate=rate[5-s],pending=float(pending),hidden=int(pending>0),
                             excess=float(excess),reverse_ms=reverse_ms,reverse_observed=reverse_observed,
                             **matched.features(t,s,depth[s]),origin=t,stop=end,side=s,elapsed_ms=(end-t)/MS,
                             width=sign*(mid-price),adverse=sign*(mid-final),
                             edge=sign*(final-price),trade_intensity=rate[4+s],
                             touch=inclusive>0,strict=strict>depth[s],inclusive=inclusive>depth[s]))
    pair_exits(rows,service)
    report=dict(scored=scored,price_changes=len(changes),excluded=dict(diag),counts=counts.tolist(),
                gain_nats=gain.tolist(),gain_per_mark=float(gain.sum()/counts.sum()) if counts.sum() else None)
    report['stale_sides']=sum(r['stale'] for r in rows)
    valid=[r for r in rows if not r['stale']]
    if valid:
        report['elapsed_ms']=np.percentile([r['elapsed_ms'] for r in valid],[0,50,95,100]).tolist()
    for k in ('all','touch','strict','inclusive'):
        subset=[r for r in valid if k=='all' or r[k]]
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

"""Fixed-clock public flow study. No private position or synthetic fills."""
from pathlib import Path
from collections import defaultdict
import json
from decimal import Decimal
import numpy as np
if __package__:
    from .matching import Matched
    from .queue_law import passage
    from .study_comparison import packets
    from .study_adverse import ticks
    from .joint_price import forecasts
else:
    from matching import Matched
    from queue_law import passage
    from study_comparison import packets
    from study_adverse import ticks
    from joint_price import forecasts


def auc(score, event):
    yes, no = score[event], np.sort(score[~event])
    if not len(yes) or not len(no):
        return None
    return float((no.searchsorted(yes)+no.searchsorted(yes,side="right")).mean()/(2*len(no)))


def compare(y, scores):
    loss = {k:float(np.sum((y-x)**2)) for k,x in scores.items()}
    return dict(events=int(y.sum()),positive=int((y>0).sum()),loss=loss,
                skill={k:1-v/loss['mean'] if loss['mean'] else None for k,v in loss.items()},
                auc={k:auc(v,y>0) for k,v in scores.items()})


def run(root, ms, *, match_bounds=None):
    with (root/'report10').open() as f:
        first=next(r for r in map(json.loads,f) if r['installed'] and r.get('beta_per_second'))
    beta=np.array(first['beta_per_second'])
    with (root/'wire10.tsv').open() as w,(root/'data10/visibility.tsv').open() as tape:
        events=list(packets(w,tape))
    times=np.array([a[0] for a in events],dtype=np.int64)
    marks=np.array([a[1] for a in events])
    top=None
    book=[]
    trade=[]
    ticker=[]
    with (root/'wire10.tsv').open() as f:
        for l in f:
            _,_,tx,kind,b,a,B,A,m,p,q,nq=l.split()
            if kind=='bookTicker':
                top=(ticks(a),ticks(b),(float(B)-float(A))/(float(B)+float(A)), Decimal(A), Decimal(B))
                ticker.append((int(tx)*1_000_000,len(book),sum(top[:2])/2))
            book.append(top)
            trade.append((int(m),ticks(p),Decimal(nq) if nq!='-' else None, int(tx)*1_000_000) if kind=='aggTrade' else None)
    matched=Matched(times,trade,ticker,beta,match_bounds) if match_bounds is not None else None
    step=ms*1000000
    origins=[(t,t+step,beta) for t in range(first['as_of_ns'],int(times[-1])-step+1,step)]
    diag=defaultdict(int)
    fits=forecasts(events,origins,details=True,flow=True,diagnostics=diag)
    # Directly observed past rates. First tied packet has no preceding exposure.
    pos=times.searchsorted(times[0],side='right')
    z=np.zeros((len(beta),8))
    total=np.zeros(8)
    prev=int(times[0])
    rows=[]
    for (t,end,_),(fit,frozen) in zip(origins,fits,strict=True):
        j=times.searchsorted(t,side='right')
        stop=times.searchsorted(end,side='right')
        while pos<j:
            now=int(times[pos])
            z*=np.exp(-beta[:,None]*((now-prev)*1e-9))
            z+=beta[:,None]*marks[pos]
            total+=marks[pos]
            prev=now
            pos+=1
        if fit is None or not j or book[j-1] is None:
            continue
        elapsed=(t-int(times[0]))*1e-9
        recent=z*np.exp(-beta[:,None]*((t-prev)*1e-9))/(-np.expm1(-beta[:,None]*elapsed))
        rates=dict(mean=total/elapsed,recent=recent.mean(axis=0))
        forecasts_at_t={k:v*(step*1e-9) for k,v in rates.items()}
        forecasts_at_t.update(hawkes=fit,frozen=frozen)
        a,b,imb,*depth=book[j-1]
        tape=[(times[k],trade[k],sum(book[k-1][:2])/2) for k in range(j,stop)]
        # Sensitivity only. Exchange ms and host UTC may not be synchronized.
        timely=[item for item in tape if item[1] and item[1][3]>t]
        mid=sum(book[stop-1][:2])/2
        counts=marks[j:stop].sum(axis=0)
        for s in (0,1): # ask hit by buys; bid hit by sells
            sign=2*s-1
            price=(a,b)[s]
            labels=passage(tape,t,end,s,price,depth[s],(a+b)/2,mid,depth[s])
            fresh=passage(timely,t,end,s,price,depth[s],(a+b)/2,mid,depth[s])
            r=dict(start=t,side=s,**labels,**{'fresh_'+k:v for k,v in fresh.items()},depth=float(depth[s]),opposite=float(depth[1-s]),spread=a-b,
                   edge=sign*(mid-price),imb=-sign*imb,change=mid-(a+b)/2)
            for name,v in dict(actual=counts,**forecasts_at_t).items():
                for key,x in [('add',v[2*s]),('flow',v[4+s]),('decrease',v[1+2*s]),('jump',v[6+s])]:
                    r[name+'_'+key]=float(x)
            if matched is not None:
                outcome=matched.label(r,end,price,depth[s],(a+b)/2)
                if outcome is None:
                    diag['missing_matched_side']+=1
                    continue
                r.update({'native_'+key:value for key,value in outcome.items()})
            rows.append(r)
    return rows,dict(origins=len(origins),usable=len({r["start"] for r in rows}),usable_sides=len(rows),missing=dict(diag),beta=beta.tolist())


def summarize(rows):
    if not rows:
        return {}
    def arr(k):return np.asarray([r[k] for r in rows])
    out={}
    for target in ('flow','decrease','jump'):
        scores={k:arr(k+'_'+target) for k in ('mean','recent','hawkes','frozen')}
        out[target]=compare(arr('actual_'+target),scores)
        out[target]['imbalance_auc']=auc(arr('imb'),arr('actual_'+target)>0)
    q=np.array([np.nan if r['qty'] is None else r['qty'] for r in rows])
    valid=np.isfinite(q)
    out['touch_n']=int((q>0).sum())
    out['touch_auc']={k:auc(arr(k)[valid],q[valid]>0) for k in
                      ('imb','mean_flow','recent_flow','hawkes_flow','hawkes_decrease','hawkes_jump')}
    edge=arr('edge')
    for kind in ('flow','jump'):
        high=arr('hawkes_'+kind)>arr('mean_'+kind)
        for name,mask in [('above',high),('other',~high)]:
            take=mask & (q>0)
            w=q[take]
            out[kind+'_'+name]=dict(windows=int((mask&valid).sum()),consumed=len(w),volume=float(w.sum()),
                effective=float(w.sum()**2/(w@w)) if len(w) else None,
                mean_edge=float(edge[take].mean()) if len(w) else None,
                weighted_edge=float(w@edge[take]/w.sum()) if len(w) else None)
    return out


if __name__=='__main__':
    import csv,sys
    folder=Path(sys.argv[2])
    folder.mkdir(parents=True,exist_ok=True)
    for ms in (250,1000):
        rows,report=run(Path(sys.argv[1]),ms)
        if rows:
            with (folder/f'{ms}.csv').open('w') as f:
                writer=csv.DictWriter(f,fieldnames=rows[0])
                writer.writeheader()
                writer.writerows(rows)
        for s,k in enumerate(('ask','bid')):
            report[k]=summarize([r for r in rows if r['side']==s])
        (folder/f'{ms}.json').write_text(json.dumps(report,indent=2,allow_nan=False))

"""Causal joint quantity filter. The unobserved sides share a mark law."""
import json
from collections import Counter,defaultdict
from pathlib import Path
import sys
import numpy as np
if __package__:
    from .continuous_cash import exact
    from .native_capture import bridge
    from .pending_service import tape,strict_interior
else:
    from continuous_cash import exact
    from native_capture import bridge
    from pending_service import tape,strict_interior


def update(book, levels):
    # Absolute replacement quantities. Multiple changes of the same level
    # telescope across reports; a snapshot edge is not evidence of a trade.
    net=0
    lo,hi=(min(book),max(book)) if book else (1,0)
    for price,quantity in levels:
        p=exact(price,100)
        q=exact(quantity,1000)
        old=book.get(p)
        if old is not None:
            net+=q-old
        elif q and lo<=p<=hi:
            net+=q
        if q:
            book[p]=q
        else:
            book.pop(p,None)
    return net


def sign(x):
    return int(x>0)-int(x<0)


def observations(root):
    with (root/'data/native.tsv').open() as f, (root/'data/stages.tsv').open() as stages:
        snapshot=json.loads(next(f).split('\t',3)[3])
        next(stages)
        books=[{exact(p,100):exact(q,1000) for p,q in snapshot[k]} for k in ('bids','asks')]
        seq=snapshot['lastUpdateId']
        ready=False
        quote=frontier=previous=None
        index=0
        depth=[0,0]
        removal=[0,0]
        refill=[0,0]
        for stage in stages:
            d=json.loads(next(f).split('\t',3)[3])['data']
            if d['e']=='depthUpdate' and bridge(seq,d,ready):
                seq=d['u']
                for s,key in enumerate('ba'):
                    delta=update(books[s],d[key])
                    if ready:
                        depth[s]+=delta
                if (seq,max(books[0]),min(books[1]))!=tuple(map(int,stage.split()[5:8])):
                    raise ValueError('depth identity mismatch')
                ready=True
                continue
            if not ready:
                continue
            if d['e']=='aggTrade' and quote is not None:
                index+=1
                frontier=d['T']
            if d['e']!='bookTicker':
                continue
            old=quote
            quote=tuple((exact(d[k],100),exact(d[k.upper()],1000)) for k in 'ba')
            if old is None:
                continue
            direction=tuple(sign(x[0]-y[0]) for x,y in zip(quote,old))
            for s,((px,q),(prior,n)) in enumerate(zip(quote,old)):
                if px==prior:
                    removal[s]+=max(n-q,0)
                    refill[s]+=max(q-n,0)
                elif direction[s]==2*s-1:
                    removal[s]+=n
                else:
                    refill[s]+=q
            if not any(direction):
                continue
            tx=d['T']
            obs=(*direction,sign(depth[1]-depth[0]),sign(removal[0]-removal[1]),sign(refill[0]-refill[1]))
            depth=[0,0]
            removal=[0,0]
            refill=[0,0]
            if frontier is None or tx<=frontier+1:
                previous=None
                continue
            yield index,tx,previous is None or frontier>=previous,obs,tuple(x[1] for x in quote)
            previous=tx


def labels(root,sequence):
    prints=list(tape(root))
    times=[x[1] for x in prints]
    if times!=sorted(times):
        raise ValueError('nonmonotone print time')
    for index,tx,reset,obs,_ in sequence:
        interval=strict_interior(times,index,tx)
        if interval is None:
            break
        _,a,b=interval
        q=[0,0]
        for _,_,s,n,_ in prints[a:b]:
            q[s]+=n
        yield reset,obs,tuple(q)


def mask(q):
    return int(q[0]>0)+2*int(q[1]>0)


def training_counts(rows,weights):
    counts=Counter()
    prior=None
    for (reset,obs,q),w in zip(rows,weights,strict=True):
        if not np.isfinite(w) or w<=0:
            raise ValueError('invalid cohort weight')
        counts[4 if reset else prior,obs,q]+=w
        prior=mask(q)
    return [[s,d,q,n] for (s,d,q),n in sorted(counts.items())]


def train(root):
    rows=list(labels(root,observations(root)))
    return training_counts(rows,[1]*len(rows))


def frontier_control(root):
    # Post hoc sensitivity only. One unit of mass per last published
    # matching timestamp. This changes the target population of cuts.
    sequence=list(observations(root))
    rows=list(labels(root,sequence))
    times=[x[1] for x in tape(root)]
    keys=[times[r[0]-1] for r in sequence[:len(rows)]]
    counts=Counter(keys)
    return training_counts(rows,(1/counts[k] for k in keys))


def kernel(records,width):
    totals=Counter()
    cells=defaultdict(Counter)
    for s,d,q,n in records:
        totals[s]+=n
        cells[s,tuple(d[:width])][tuple(q)]+=n
    if any(not totals[mask(q)] for _,_,q,_ in records):
        raise ValueError('unidentified destination')
    return {(i,d):{q:n/totals[i] for q,n in marks.items()} for (i,d),marks in cells.items()}


def advance(law,prior,reset,obs):
    if not reset and prior is None:
        return None,None
    weights={4:1.} if reset else prior
    mass=defaultdict(float)
    for i,p in weights.items():
        for q,v in law.get((i,obs),{}).items():
            mass[q]+=p*v
    z=sum(mass.values())
    if z<=0:
        return None,None
    post=defaultdict(float)
    for q in mass:
        mass[q]/=z
        post[mask(q)]+=mass[q]
    return post,dict(mass)


if __name__=='__main__' and sys.argv[1]=='train':
    print(json.dumps(train(Path(sys.argv[2])),allow_nan=False))


def summarize(dist):
    q=np.array(list(dist),float)
    p=np.array(list(dist.values()))
    return p@(q>0),p@q,p@(q*q)


def crps(dist,y):
    # Discrete integral of squared CDF error; no tail cutoff.
    q=np.asarray(list(dist),float)
    p=np.array(list(dist.values()))
    order=q.argsort(axis=0)
    x=np.take_along_axis(q,order,axis=0)
    w=p[order]
    return (w*(np.abs(x-y)-x*(2*w.cumsum(axis=0)-1-w))).sum(axis=0)


def predict(law,width,sequence):
    prior=None
    for _,_,reset,d,_ in sequence:
        yield prior
        prior,_=advance(law,prior,reset,d[:width])


def audit(records,root):
    seq=list(observations(root))
    laws={width:kernel(records,width) for width in range(2,6)}
    # Freeze source weights on the observation stream before opening labels.
    paths={w:list(predict(l,w,seq)) for w,l in laws.items()}
    actual=list(labels(root,seq))
    supported=Counter()
    results=defaultdict(list)
    for i,(reset,obs,q) in enumerate(actual):
        ds={w:advance(l,paths[w][i],reset,obs[:w])[1] for w,l in laws.items()}
        supported.update(w for w,x in ds.items() if x)
        if not all(ds.values()):
            continue
        y=np.array(q,dtype=float)
        depth=np.array(seq[i][-1])
        results['actual'].append([y>0,y,y*y,y>depth,np.maximum(0,y-depth)])
        for w,dist in ds.items():
            p,mean,second=summarize(dist)
            qv=np.asarray(list(dist),float)
            weights=np.asarray(list(dist.values()))
            exceed=weights@(qv>depth)
            excess=weights@np.maximum(0,qv-depth)
            results[w].append([p,mean,second,exceed,excess,(p-(y>0))**2,(mean-y)**2,crps(dist,y),
                               y>qv.max(axis=0),(exceed-(y>depth))**2,(excess-np.maximum(0,y-depth))**2])
    if not results:
        raise ValueError('no common support')
    return dict(origins=len(seq),settled=len(actual),supported=dict(supported),
                common=len(results['actual']),means={k:dict(zip(
                ['prob','lots','second','over_depth','excess','brier','mse','crps','outside_tail','over_brier','excess_mse'],np.mean(v,axis=0).tolist()))
                for k,v in results.items()})


if __name__=='__main__' and sys.argv[1]!='train':
    print(json.dumps(audit(json.loads(Path(sys.argv[1]).read_text()),Path(sys.argv[2])),allow_nan=False,indent=2))

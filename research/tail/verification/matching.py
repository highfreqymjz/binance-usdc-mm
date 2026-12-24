"""Public SOLUSDC attribution. Exchange-time labels never enter origin features."""
from bisect import bisect_right, bisect_left
from decimal import Decimal
from itertools import islice
import json
import numpy as np
if __package__:
    from .queue_law import passage
else:
    from queue_law import passage

MS = 1_000_000


def clock_range(probes, visibility):
    """Constant offset sensitivity envelope. Timestamps are truncated ms.
    HTTP server clock must be between the local send/receive instants.
    Intersect the probes; allow the observed study-wall displacement range.
    """
    if not probes or not visibility or any(l>r for l,_,r in probes):
        raise ValueError('no valid time observations')
    low=max(server*MS-r for l,server,r in probes)
    high=min((server+1)*MS-l for l,server,r in probes)
    if low>=high:
        raise ValueError('no common clock offset')
    return low+min(visibility), high+max(visibility)


def calibration(root):
    with (root/'clock.tsv').open() as f:
        probes=[tuple(map(int,l.split())) for l in f if len(l.split())==3]
    with (root/'data10/visibility.tsv').open() as f:
        differences=[int(r[2])-int(r[1]) for r in map(str.split,islice(f,2,None))]
    return clock_range(probes,differences)


def milliseconds(arr):
    return {str(k):float(np.percentile(arr,k))/MS for k in (0,50,95,100)} if arr else None


def latency(root):
    delays={}; gaps=[]; last=None; count=0
    with (root/'wire10.tsv').open() as w,(root/'stream.jsonl').open() as raw, (root/'data10/visibility.tsv').open() as v:
        for line,msg,vis in zip(w,raw,islice(v,2,None),strict=True):
            d=json.loads(msg)['data']
            _,received,tx,kind,*_=line.split()
            if kind!=d['e'] or int(tx)!=d.get('T',d['E']):
                raise ValueError('raw and parsed packets disagree')
            if kind not in ('aggTrade','bookTicker'):
                continue
            if kind=='aggTrade':
                if last is not None and d['a']!=last+1:
                    gaps.append((last,d['a']))
                last=d['a']
                count+=1
            read,visible,wall,*_=map(int,vis.split())
            row=delays.setdefault(kind,dict(publish=[],transport=[],ingest=[],clock_check=[],total=[]))
            row['publish'].append((d['E']-d['T'])*MS)
            row['transport'].append(int(received)-d['E']*MS)
            row['ingest'].append(wall-int(received)-(visible-read))
            row['clock_check'].append(visible-read)
            row['total'].append(wall-d['T']*MS)
    return dict(offset_ns=calibration(root),trade_count=count,aggregate_id_gaps=gaps,
                ms={k:{j:milliseconds(x) for j,x in m.items()} for k,m in delays.items()})


class Matched:
    def __init__(self,times,trade,ticker,beta,bounds):
        self.bounds=bounds
        self.beta=beta
        self.ticker=sorted(ticker)
        self.stamps=[a for a,_,_ in self.ticker]
        # Strictly pre-millisecond mid, never an arbitrary within-ms ordering.
        self.prints=sorted(((tr[3],i,tr) for i,tr in enumerate(trade) if tr is not None))
        self.tx=[a for a,_,_ in self.prints]
        self.times=times
        self.history={}
        for s in (0,1):
            samples=[(times[i],tr[2]) for i,tr in enumerate(trade) if tr and tr[0]==s]
            self.history[s]=(np.array([t for t,_ in samples],dtype=np.int64),
                             np.array([float(v) if v is not None else np.nan for _,v in samples]))
        self.end=min(self.tx[-1],self.stamps[-1]) if self.tx and self.stamps else None

    def features(self,t,side,depth):
        # Only packets visible by t; no use of exchange-time sorted labels.
        stamps,sizes=self.history[side]
        j=stamps.searchsorted(t,side='right')
        if not j or not np.isfinite(sizes[:j]).all():
            return dict(mark_mean=None,mark_tail=None,mark_excess=None)
        units=sizes[:j]/float(depth)
        ages=(t-stamps[:j])*1e-9
        # Subtract the common minimum age for each normalized kernel.
        w=np.exp(-self.beta[:,None]*(ages-ages[-1]))
        weight=(w/w.sum(axis=1,keepdims=True)).mean(axis=0)
        return dict(mark_mean=float(weight@units),mark_tail=float(weight@(units>1)),
                    mark_excess=float(weight@np.maximum(units-1,0)))

    def label(self,r,end,price,depth,mid):
        start=r['start']
        side=r['side']
        lo,hi=self.bounds
        if self.end is None or end+max(hi,0)>=self.end:
            return None
        result=self.features(start,side,depth)
        left=bisect_right(self.tx,start+min(0,lo)-MS)
        right=bisect_right(self.tx,end+max(hi,0))
        tape=[]
        lower=upper=Decimal(0)
        late=0
        for tx,i,tr in self.prints[left:right]:
            if tr[:2]!=(side,price) or self.times[i]<=start:
                continue
            if tr[2] is None:
                return None
            if tx+MS>start+lo and tx<=end+hi:
                upper+=tr[2]
            if tx>start+hi and tx+MS<=end+lo:
                lower+=tr[2]
            if start<tx<=end:
                before=bisect_left(self.stamps,tx)
                if not before:
                    return None
                tape.append((tx,tr,self.ticker[before-1][2]))
                late+=int(self.times[i]>end)
        idx=bisect_right(self.stamps,end)
        if not idx:
            return None
        finish=self.ticker[idx-1][2]
        y=passage(tape,start,end,side,price,depth,mid,finish,depth)
        # Observed tail, conditional shift relative to the decision mid.
        d=sum((tr[2] for _,tr,_ in tape),Decimal(0))
        signed=(2*side-1)*(mid-finish)
        # The book within a trade's millisecond cannot be sequenced
        # against the aggregated volume. Enclose every observed ordering.
        post_lo=post_hi=None
        tied=None
        if y['cross']:
            stamp=start+round(y['wait_ms']*MS)
            i,j=bisect_left(self.stamps,stamp),bisect_right(self.stamps,stamp)
            changes=[(2*side-1)*(b[2]-finish) for b in self.ticker[i-1:j]]
            post_lo,post_hi=min(changes),max(changes)
            tied=int(j>i)
        result.update(y,post_lo=post_lo,post_hi=post_hi,tied=tied,excess=float(max(d-depth,0)),ratio=float(d/depth),
                      move=signed,edge_native=(2*side-1)*(finish-price),
                      lower_cross=int(lower>depth),upper_cross=int(upper>depth),
                      lower_touch=int(lower>0),upper_touch=int(upper>0),late=late,
                      before=y['adverse']-y['post'] if y['cross'] else None,
                      price=price)
        return result

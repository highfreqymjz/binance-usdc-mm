"""Paired, event-stopped public service diagnostic. No orders or private fill inference."""
from bisect import bisect_left, bisect_right
from collections import defaultdict
from decimal import Decimal
from itertools import groupby, islice
import json
from pathlib import Path
from statistics import mean
import sys
if __package__:
    from .matching import MS, calibration
    from .native_capture import ticks
else:
    from matching import MS, calibration
    from native_capture import ticks


def lots(q):
    n=Decimal(q)*1000
    if n<0 or n!=int(n):
        raise ValueError('invalid ETH quantity')
    return int(n)


def service(initial,current,prior,future):
    """A surviving earlier queue under trade-only depletion, bounded by visible depth.
    Prior volume in excess of initial display makes survival unidentified.
    """
    if prior>initial:
        return None
    ahead=min(current,initial-prior)
    return max(0,future-ahead),max(0,future-current)


def unit_bounds(keep,restart,future,price_delta):
    """First-lot increment over rejoining when ahead cancels are unobserved.
    Bounds condition on survival at the cut and trade-only future service.
    """
    if not 0 <= restart <= keep <= future:
        raise ValueError('invalid FIFO support')
    endpoints=[price_delta*(int(amount>0)-int(restart>0)) for amount in (keep,future)]
    return min(endpoints),max(endpoints)


def measure(root):
    low,high=calibration(root)
    tape=defaultdict(list)
    books=[]
    last_id=None
    end=None
    with (root/'stream.jsonl').open() as frames,(root/'data10/stages.tsv').open() as stages:
        for line,stage in zip(frames,islice(stages,2,None),strict=True):
            d=json.loads(line)['data']
            seen=int(stage.split()[4])
            if d['e']=='aggTrade':
                if last_id is not None and last_id+1!=d['a']:
                    raise ValueError('missing trade')
                last_id=d['a']
                stamp=d['T']*MS
                if end is not None and stamp<end:
                    raise ValueError('unordered trades')
                end=stamp
                tape[int(not d['m']),ticks(d['p'])].append((stamp,seen,lots(d['nq'])))
            if d['e']=='bookTicker':
                books.append((d['T']*MS,seen,(ticks(d['b']),ticks(d['a'])),(lots(d['B']),lots(d['A']))))
    if end is None or any(a[0]>b[0] or a[1]>b[1] for a,b in zip(books,books[1:])):
        raise ValueError('invalid market tape')
    times=[x[1] for x in books]
    def volume(s,px,start,stop):
        seq=tape[s,px]
        return seq[bisect_left(seq,(start+1,)):bisect_left(seq,(stop,))]
    results={}
    for s in (0,1):
        other=1-s
        until=[len(books)]*len(books)
        for i in range(len(books)-2,-1,-1):
            until[i]=until[i+1] if books[i][2][other]==books[i+1][2][other] else i+1
        counts=defaultdict(int)
        rows=[]
        bounds=[]
        for px,group in groupby(enumerate(books),lambda pair:pair[1][2][s]):
            g=list(group)
            start,(_,seen,prices,depth)=g[0]
            stop=g[-1][0]+1
            if stop>=len(books) or books[stop][0]>=end:
                break
            total=0
            for stamp,receipt,n in volume(s,px,seen+high,books[stop][0]):
                total+=n
                if total>depth[s]:
                    break
            else:
                continue
            counts['crossed']+=1
            # The originating excess is first known at receipt, not at exchange T.
            cut=bisect_right(times,receipt)-1
            j=until[start]
            if cut<start or j<=cut or j==len(books) or books[j][0]>=end or books[j][0]<=receipt+high:
                counts['lost_or_censored']+=1
                continue
            reverse=prices[other]
            prior=sum(v for t,w,v in volume(other,reverse,seen+high,receipt+low-MS) if w<=receipt)
            future=sum(v for t,w,v in volume(other,reverse,receipt+high,books[j][0]) if w>receipt)
            pair=service(depth[other],books[cut][3][other],prior,future)
            if pair is None:
                counts['prior_exhausted']+=1
                continue
            keep,restart=pair
            terminal=sum(books[j][2])/2
            sign=1-2*s
            delta=sign*(reverse-terminal)
            bounds.append(unit_bounds(keep,restart,future,delta))
            rows.append((keep,restart,delta,sign*(terminal-px)))
        counts['eligible']=len(rows)
        counts['keep_first']=sum(a>0 for a,b,_,_ in rows)
        counts['restart_first']=sum(b>0 for a,b,_,_ in rows)
        counts['additional']=sum(a>0 and b==0 for a,b,_,_ in rows)
        # Conditional on this side crossing. A residual unit is marked at
        # the opposite price change. Retained and renewed service share one tape.
        for name,idx in [('keep',0),('restart',1)]:
            counts[name+'_unit_ticks']=mean(y+x*(row[idx]>0) for row in rows for x,y in [row[2:]]) if rows else None
        counts['extra_unit_ticks']=mean(x*((a>0)-(b>0)) for a,b,x,y in rows) if rows else None
        counts['rank_interval_ticks']=[mean(v) for v in zip(*bounds)] if bounds else None
        counts['rank_ambiguous']=sum(lo!=hi for lo,hi in bounds)
        counts['extra_volume_lots']=sum(a-b for a,b,x,y in rows)
        results[['bid','ask'][s]]=dict(counts)
    return results


if __name__=='__main__':
    print(json.dumps(measure(Path(sys.argv[1])),indent=2))

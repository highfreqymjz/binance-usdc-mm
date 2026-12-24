"""Frozen previous-tape arrival scale; no training on returns."""
from bisect import bisect_left
from pathlib import Path
import json,sys
from operating import calibration,read_market,replay,commands


def scale(books,prints):
    # Positive distance from strictly prior midpoint. Exponential mark MLE.
    times=[r[0] for r in books]
    total=count=0
    for t,s,p,n in prints:
        j=bisect_left(times,t)-1
        if j<0 or not n:
            continue
        d=(2*s-1)*(sum(books[j][2])-2*p)
        if d>0:
            total+=d
            count+=1
    if not count:
        raise ValueError('unidentified penetration')
    return total/(2*count)


def plans(books,limits,delta):
    base=list(commands(books,None,limits))
    plans={'touch':base,'as_band':[],'shock':[],'recovery':[]}
    # Prices and displayed volumes ordered ask, bid.
    shock=[False,False]
    active=[False,False]
    prev=None
    j=0
    for _,done,px,qty in books:
        changed=prev is None or prev[0]!=px
        if changed:
            row=base[j]
            j+=1
            if done!=row[0]:
                raise ValueError('unaligned')
            ok=(px[0]-px[1])/2>=delta
            plans['as_band'].append((*row[:4],(ok,ok)))
        before=tuple(active)
        if prev:
            old,oldqty=prev
            for s in (0,1):
                sign=2*s-1
                if px[s]!=old[s]:
                    shock[s]=sign*(px[s]-old[s])<0
                    active[s]=False
                elif shock[s]:
                    # Same price: own queue recovering, no fresh adverse
                    # opposite quote pressure. Withdraw on renewed depletion.
                    opp=1-s
                    pressure=sign*(px[opp]-old[opp])<0 or (
                        px[opp]==old[opp] and qty[opp]>oldqty[opp])
                    if pressure or qty[s]<oldqty[s]:
                        active[s]=False
                    elif qty[s]>oldqty[s]:
                        active[s]=True
        if changed:
            plans['shock'].append((*row[:4],tuple(shock)))
        if changed or before!=tuple(active):
            plans['recovery'].append((done,done,px,row[3],tuple(active)))
        prev=px,qty
    return plans


def impact_clusters(books,trades):
    """One penetration and signed response per passive side and matching ms."""
    times=[b[0] for b in books]
    changes=[(b[0],b[2]) for i,b in enumerate(books) if not i or b[2]!=books[i-1][2]]
    from itertools import groupby
    from bisect import bisect_right
    for t,group in groupby(trades,key=lambda x:x[0]):
        j=bisect_left(times,t)-1
        k=bisect_right(changes,t,key=lambda row:row[0])
        if j<0 or k==len(changes):
            continue
        final=changes[bisect_right(changes,changes[k][0],key=lambda row:row[0])-1][1]
        old=sum(books[j][2])
        deepest={}
        for _,s,p,n in group:
            d=(2*s-1)*(old-2*p)
            if n and d>0:
                deepest[s]=max(deepest.get(s,0),d)
        for s,d in deepest.items():
            yield d/2,(2*s-1)*(old-sum(final))/2


def impact_at_band(books,trades,delta):
    hits=[c for d,c in impact_clusters(books,trades) if d>=delta]
    if not hits:
        raise ValueError('unidentified impact')
    return sum(hits)/len(hits),len(hits)


def displaced(books,limits,delta):
    from math import ceil
    plans_out={'as_limit':[],'reserve':[]}
    prev=None
    for _,done,px,qty in books:
        if px==prev:
            continue
        prev=px
        mid=sum(px)/2
        # Weighted midpoint shifts away from the side being depleted.
        micro=(px[0]*qty[1]+px[1]*qty[0])/sum(qty)
        for name,center in zip(plans_out,(mid,micro)):
            quotes=(ceil(center+delta),-ceil(delta-center))
            if quotes[1]<limits['min_price'] or quotes[0]>limits['max_price']:
                raise ValueError('price out of bounds')
            sizes=tuple(max(limits['min_quantity'],-(-limits['min_notional_product_atoms']//p)) for p in quotes)
            if max(sizes)>limits['max_quantity']:
                raise ValueError('size out of bounds')
            plans_out[name].append((done,done,quotes,sizes,(True,True)))
    return plans_out


def run(names,limits,passive=False,impact=False):
    delta=last=None
    for root in map(Path,names):
        _,hi=calibration(root)
        books,trades=read_market(root,hi)
        with (root/'stream.jsonl').open() as stream:
            symbol=json.loads(next(stream))['data']['s']
        if symbol!='ETHUSDC':
            raise ValueError('symbol')
        if last is not None and last>=books[0][0]:
            raise ValueError('overlapping tapes')
        last=books[-1][0]
        if delta is not None:
            data={'delta':delta,'paths':{}}
            if impact:
                data.update(impact=move,crossings=count)
                if delta+move<=0:
                    raise ValueError('unsupported signed distance')
                study={'adjusted':displaced(books,limits,delta+move)['as_limit']}
            else:
                study=plans(books,limits,delta)
            if passive and not impact:
                del study['shock'],study['as_band']
                study.update(displaced(books,limits,delta))
            for key,plan in study.items():
                data[key]=[len(plan),sum(sum(row[-1]) for row in plan)]
                for mode in ('keep','net'):
                    for front in (False,True):
                        for late in (False,True):
                            for sweep in (False,True):
                                r,_=replay(books,trades,plan,mode,late,front,sweep,passive)
                                data['paths'][f'{key}_{mode}_{int(front)}{int(late)}{int(sweep)}']=r
            Path('impact' if impact else 'passive' if passive else 'reversal',root.name+'.json').write_text(json.dumps(data,indent=2))
        delta=scale(books,trades)
        if impact:
            move,count=impact_at_band(books,trades,delta)
        print(root,delta,flush=True)


if __name__=='__main__':
    limits=json.loads(Path(sys.argv[1]).read_text().splitlines()[0])[1]['contract']['limits']
    import argparse
    parser=argparse.ArgumentParser()
    parser.add_argument('tapes',nargs='+')
    parser.add_argument('--mode',choices=['touch','passive','impact'],default='touch')
    args=parser.parse_args(sys.argv[2:])
    run(args.tapes,limits,args.mode!='touch',args.mode=='impact')

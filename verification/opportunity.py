"""Event-stopped public opportunity audit. No fitting, no trading."""
from bisect import bisect_right
from collections import Counter, defaultdict
from pathlib import Path
import sys,json
from continuous_cash import read_market
from matching import MS,calibration


def curve(atoms):
    # atoms[available lots] = sum of per-lot markouts in half ticks.
    slope=sum(atoms.values())
    y=last=0
    for q in sorted(atoms):
        y+=(q-last)*slope
        yield q,y/2
        last=q
        slope-=atoms[q]


def generations(books,s):
    it=iter(books)
    prev=next(it)
    for b in it:
        if prev[2][s]!=b[2][s]:
            yield prev,b
            prev=b


def service(volume,boundary,ahead):
    return max(0,volume-ahead),max(0,volume+boundary-ahead)


def audit(root,limits):
    with (root/'stream.jsonl').open() as f:
        if json.loads(next(f))['data']['s']!='ETHUSDC':
            raise ValueError('wrong symbol')
    _,hi=calibration(root)
    arrivals=[] if (root/'data/native.tsv').exists() else None
    books,trades=read_market(root,hi,arrivals)
    receipt={id(b):a for b,a in zip(books,arrivals,strict=True)} if arrivals else {}
    final={row[0]:row[2] for row in books}
    times=[t[0] for t in trades]
    stats=defaultdict(Counter)
    atoms=defaultdict(Counter)
    diag=Counter()
    for s,side in enumerate(('ask','bid')):
        sign=2*s-1
        for origin,(stop,_,_,_) in generations(books,s):
            t,ready,prices,depth=origin
            arrival=receipt.get(id(origin))
            diag['generations']+=1
            if stop>=times[-1]:
                diag['censored']+=1
                continue
            p=prices[s]
            q=max(limits['min_quantity'],(limits['min_notional_product_atoms']+p-1)//p)
            edge=sign*(sum(final[stop])-2*p)
            spread=prices[0]-prices[1]
            if spread<=0 or q>limits['max_quantity']:
                raise ValueError('invalid quote')
            diag['max_min_lots']=max(q,diag['max_min_lots'])
            diag['inside_ticks']+=spread-1
            diag['wide']+=spread>1
            diag['late']+=ready>=stop
            if arrival is not None:
                if arrival>ready:
                    raise ValueError('arrival after decision')
                diag['native']+=1
                diag['late_at_receipt']+=arrival>=stop
                diag['late_during_local']+=arrival<stop<=ready
            volume=boundary=ideal=at_receipt=0
            deeper=Counter()
            for u,k,px,n in trades[bisect_right(times,t):bisect_right(times,stop)]:
                if k!=s or not n:
                    continue
                distance=sign*(p-px)
                if distance>0 and u>ready:
                    deeper[distance,u==stop]+=n
                if px!=p:
                    continue
                ideal+=n*(u<stop)
                if arrival is not None and arrival<u<stop:
                    at_receipt+=n
                if u>ready:
                    volume+=n*(u<stop)
                    boundary+=n*(u==stop)
            # Mechanical diversion of strict old-touch flow. Each price is
            # a separate counterfactual, never sum its fills with other prices.
            for improve in range(1,spread):
                price=p+sign*improve
                lots=max(limits['min_quantity'],(limits['min_notional_product_atoms']+price-1)//price)
                b=min(lots,volume)
                stats['inside_'+str(improve)].update(n=1,filled=int(b>0),lots=b,
                    gross=b*(edge-2*improve)/2)
            for (distance,tie),v in deeper.items():
                key='deep_boundary' if tie else 'deep_strict'
                price=p-sign*distance
                fill=min(v,max(limits['min_quantity'],(limits['min_notional_product_atoms']+price-1)//price))
                stats[key].update(n=1,lots=fill,gross=fill*(edge+2*distance)/2)
            for rank,ahead in [('front',0),('display',depth[s])]:
                key=side+'_'+rank
                v,full=service(volume,boundary,ahead)
                b=min(q,v)
                end=min(q,full)
                gross=b*edge/2
                other=end*edge/2
                row=dict(n=1,filled=int(bool(b)),lots=b,spread=b*spread/2,
                         gross=gross,low=min(gross,other),high=max(gross,other),
                         perfect=max(0,gross),perfect_high=max(0,gross,other),
                         winners=int(gross>0),losers=int(gross<0),
                         ideal=min(q,max(0,ideal-ahead))*edge/2,
                         extra=int(v>q)*edge/2,notional=b*p)
                if arrival is not None:
                    row['receipt_delta']=(min(q,max(0,at_receipt-ahead))-b)*edge/2
                for group in (key,rank+('_wide' if spread>1 else '_one'),
                              rank+('_thick' if depth[s]>depth[1-s] else '_thin')):
                    stats[group].update(row)
                    for suffix,avail in (('',v),('_upper',full if edge>0 else v),
                                         ('_lower',v if edge>0 else full)):
                        if avail:
                            atoms[group+suffix][min(avail,limits['max_quantity'])]+=edge
    return dict(first=books[0][0],last=books[-1][0],diag=diag,stats=stats,
                curves={k:list(curve(a)) for k,a in atoms.items()})


if __name__=='__main__':
    limits=json.loads(Path(sys.argv[1]).read_text().splitlines()[0])[1]['contract']['limits']
    if limits['symbol']!='ETHUSDC' or limits['units']!=dict(price_decimals=2,quantity_decimals=3,tick=1,lot=1):
        raise ValueError('unexpected scale')
    for name in sys.argv[2:]:
        root=Path(name)
        data=audit(root,limits)
        Path('opportunity',root.name+'.json').write_text(json.dumps(data))
        print(name,data['diag'],flush=True)

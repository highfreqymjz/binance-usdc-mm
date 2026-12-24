"""Public mark support diagnostic. No assumed service on price-change ties.
Output is for the strict-service proxy only, never a calibrated live law.
"""
from collections import Counter
from itertools import groupby
from pathlib import Path
import sys
import json
if __package__:
    from .continuous_cash import read
else:
    from continuous_cash import read


def packets(books,trades,size,conditional=None):
    changes={}
    prior=None
    for t,_,px,_ in books:
        if prior is not None and px!=prior:
            changes[t]=(changes.get(t,(prior,None))[0],px)
        prior=px
    prints=iter(groupby(trades,key=lambda x:x[0]))
    tx,group=next(prints,(None,None))
    end=min(books[-1][0],trades[-1][0])
    price=books[0][2]
    marks=Counter()
    tied=0
    fills=[0,0]
    opening=False
    rows=[]
    for t in sorted(set(changes).union(x[0] for x in trades)):
        if t>=end:
            break
        service=[0,0]
        if t==tx:
            for _,s,p,n in group:
                if t>books[0][0] and price[s]==p:
                    service[1-s]+=n
            tx,group=next(prints,(None,None))
        mask=int(fills[0]>0)+2*int(fills[1]>0)
        if t in changes:
            old,price=changes[t]
            if t<=books[0][0]:
                continue
            tied+=int(any(service))
            if opening:
                b,a=fills
                jump=(sum(price)-sum(old))/2
                rows.append((b,a,b*b,a*a,b*jump,a*jump,b*a,jump,jump*jump))
                if conditional is not None:
                    conditional[mask,0,0,int(2*jump),True]+=1
            fills=[0,0]
            opening=True
            # Only count service strictly preceding the stopping timestamp.
            marks[0,0,sum(price)-sum(old),1]+=1
        elif any(service):
            marks[*service,0,0]+=1
            if opening and conditional is not None:
                conditional[mask,*service,0,False]+=1
            fills=[min(size,x+y) for x,y in zip(fills,service)]
    if not rows:
        raise ValueError('no completed interval')
    means=[sum(x)/len(x) for x in zip(*rows)]
    b,a,bb,aa,bj,aj,ba,j,jj=means
    stats=dict(n=len(rows),fill=[b,a],squared=[bb,aa],fill_price=[bj,aj],
               cross=ba,price=j,price_squared=jj,net_second=bb+aa-2*ba,
               cov=[bj-b*j,aj-a*j],
               conditional=[bj/b if b else None,aj/a if a else None])
    return marks,tied,stats


if __name__=='__main__':
    books,trades,limits=read(Path(sys.argv[1]))
    sizes={max(limits['min_quantity'],-(-limits['min_notional_product_atoms']//p))
           for _,_,prices,_ in books for p in prices}
    if len(sizes)!=1:
        raise ValueError('minimum size varies across tape')
    conditional=Counter()
    marks,tied,stats=packets(books,trades,next(iter(sizes)),conditional)
    Path(sys.argv[2]+'.json').write_text(json.dumps([next(iter(sizes)),[
        [*k,w] for k,w in sorted(conditional.items())]]))
    print(json.dumps(stats))
    with open(sys.argv[2],'w') as f:
        for key,w in sorted(marks.items()):
            print(*key,w,file=f)
    print('minimum sizes',sorted(sizes),'packets',sum(marks.values()),'ambiguous stops',tied)
    Path(sys.argv[2]+'.size').write_text(str(sizes.pop()))

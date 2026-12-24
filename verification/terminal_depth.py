"""First post-cut depth stress. No intervening order fills or fees."""
import csv,json,sys
from pathlib import Path
from native_capture import bridge
from continuous_cash import exact


def sweep(q,books):
    remaining=abs(q)
    amount=levels=0
    for p,n in sorted(books[int(q<0)].items(),reverse=q>0):
        if not remaining:
            break
        taken=min(remaining,n)
        amount+=taken*p
        remaining-=taken
        levels+=1
    if remaining:
        return None
    return (amount if q>0 else -amount),levels


def terminal(root):
    last={}
    quotes=[]
    with (root/'wire10.tsv').open() as f:
        for line in f:
            _,_,t,k,b,a,*_=line.split()
            if k in ('bookTicker','aggTrade'):
                last[k]=int(t)
            if k=='bookTicker':
                quotes.append((int(t),a,b))
    cut=min(last['bookTicker'],last['aggTrade'])
    _,a,b=next(r for r in reversed(quotes) if r[0]<=cut)
    mid2=exact(a,100)+exact(b,100)
    with (root/'data/native.tsv').open() as f,(root/'data/stages.tsv').open() as stages:
        snapshot=json.loads(next(f).split('\t',3)[3])
        next(stages)
        books=[{exact(p,100):exact(q,1000) for p,q in snapshot[k]} for k in ('bids','asks')]
        seq=snapshot['lastUpdateId']
        ready=False
        for stage in stages:
            line=next(f)
            if 'depthUpdate' not in line:
                continue
            d=json.loads(line.split('\t',3)[3])['data']
            if not bridge(seq,d,ready):
                continue
            seq=d['u']
            ready=True
            for book,side in zip(books,('b','a')):
                for p,v in d[side]:
                    price,n=exact(p,100),exact(v,1000)
                    if n:
                        book[price]=n
                    else:
                        book.pop(price,None)
            if d['T']>cut:
                if (seq,max(books[0]),min(books[1]))!=tuple(map(int,stage.split()[5:8])):
                    raise ValueError('depth mismatch')
                return d['T']-cut,mid2,books


if __name__=='__main__':
    with Path('durability/exit.csv').open('w') as f:
        w=csv.writer(f)
        w.writerow(['tape','policy','gap_ms','levels','USDC','exit_turnover'])
        for file in sorted(Path('durability').glob('*.json')):
            data=json.loads(file.read_text())
            if data['response']['curve'] is None:
                continue
            book=terminal(Path(file.stem))
            print(file.stem,book[0] if book else None,flush=True)
            if book is None:
                continue
            gap,mid2,depth=book
            for policy,r in data['paths'].items():
                q=r['position']
                sale=sweep(q,depth)
                if sale is None:
                    continue
                cash2=round(r['marked']*200000)-q*mid2
                assert cash2%2==0
                w.writerow([file.stem,policy,gap,sale[1],(cash2//2+sale[0])/100000,abs(sale[0])/100000])

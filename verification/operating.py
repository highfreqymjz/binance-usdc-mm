"""Public FIFO action counterfactuals. No credentials, order transport or fitting."""
from bisect import bisect_right
from collections import Counter, deque
from pathlib import Path
import json
import sys
if __package__:
    from .continuous_cash import read_market
    from .matching import calibration, MS
else:
    from continuous_cash import read_market
    from matching import calibration, MS


class Ledger:
    def __init__(self):
        self.open=deque()
        self.cash=self.q=self.closed=self.area=self.peak=self.turnover=0
        self.last=None
        self.exits=[]

    def advance(self,t):
        if self.last is not None:
            if t<self.last:
                raise ValueError('clock regression')
            self.area+=self.q**2*(t-self.last)
        self.last=t

    def fill(self,t,side,p,n,generation):
        self.advance(t)
        sign=2*side-1
        self.cash-=sign*n*p
        self.turnover+=n*p
        self.q+=sign*n
        self.peak=max(self.peak,abs(self.q))
        while n and self.open and self.open[0][0]!=sign:
            d,u,entry,qty,g=self.open.popleft()
            done=min(qty,n)
            self.closed+=d*(p-entry)*done
            self.exits.append((t-u,done,generation-g))
            n-=done
            if qty>done:
                self.open.appendleft((d,u,entry,qty-done,g))
        if n:
            self.open.append((sign,t,p,n,generation))

    def mark(self,t,mid2):
        self.advance(t)
        residual=sum(d*n*(mid2-2*p) for d,u,p,n,g in self.open)
        total=2*self.cash+self.q*mid2
        if total!=2*self.closed+residual or self.q!=sum(d*n for d,u,p,n,g in self.open):
            raise ValueError('cash/position conservation')
        return dict(marked=total/200000,closed=self.closed/100000,open_mark=residual/200000,
                    position=self.q,peak=self.peak,exposure=self.area/1e9,turnover=self.turnover/100000,
                    completed=sum(n for _,n,_ in self.exits),
                    multi=sum(n for _,n,g in self.exits if g>1),
                    open_lots=sum(n for _,_,_,n,_ in self.open),
                    live_orders_excluded=True)


def target(px,v):
    w=(px[0]-px[1])/2
    # Forecast vector uses bid first. Public wire uses ask first.
    return (w*v[1]-v[5]>0,w*v[0]+v[4]>0)


def commands(books,receipts,limits):
    prev=(None,None)
    for i,(t,ready,px,_) in enumerate(books):
        if px==prev:
            continue
        if px[0]<=px[1]:
            raise ValueError('crossed quote')
        qty=tuple(max(limits['min_quantity'],-(-limits['min_notional_product_atoms']//p)) for p in px)
        if max(qty)>limits['max_quantity']:
            raise ValueError('unsupported size')
        yield (ready,max(t,receipts[i]) if receipts else ready,px,qty,(True,True))
        prev=px


def signals(root,hi):
    with (root/'data/conditional.jsonl').open() as f:
        size,_,state,_=json.loads(next(f))
        rows=list(map(json.loads,f))
    lengths={len(r['Ok']) for *_,r in rows if 'Ok' in r}
    if len(lengths)!=1 or not lengths.issubset({2,3}):
        raise ValueError('unknown forecast schema')
    keys=['covered','state','initial','evolving'][:lengths.pop()+1]
    plans={k:[] for k in keys}
    for tx,price,start,done,result in rows:
        px=tuple(reversed(price))
        if start>done:
            raise ValueError('forecast order')
        ok=result.get('Ok')
        for j,key in enumerate(keys):
            if ok is None:
                allow=(False,False)
            elif j==0:
                allow=(True,True)
            else:
                allow=target(px,state if j==1 else ok[j-1])
            plans[key].append((done+hi,done+hi,px,(size,size),allow))
    return plans


def consume(order,s,price,n,sweep):
    # Same tick consumes residual ahead first. A through-print scenario
    # diverts only its ordinary quantity, at our existing limit.
    limit,ahead,left,_=order
    if price!=limit:
        if not sweep or (price-limit)*(2*s-1)>=0:
            return 0
        ahead=0
    if ahead is None:
        return 0
    order[1]=max(0,ahead-n)
    fill=min(left,max(0,n-ahead))
    order[2]-=fill
    return fill


def unwind_side(q,s):
    # One open cycle. Never flip inventory or round a residual up.
    return q*(2*s-1)<0


def replay(books,trades,plan,mode,late,front=False,sweep=False,passive=False):
    # Timestamps in [t,t+MS). Earliest/latest placement of all prints in a bucket.
    end=min(books[-1][0],trades[-1][0])
    times=[b[0] for b in books]
    ledger=Ledger()
    stats=Counter()
    orders=[None,None]
    previous=[None,None]
    actions=[]
    for gen,(done,early,px,size,allow) in enumerate(plan):
        if early>done or (gen and done<plan[gen-1][0]):
            raise ValueError('unordered cuts')
        for s in (0,1):
            p=px[s] if allow[s] else None
            if mode in ('cycle','net'):
                actions.append((done,gen,0,s,px[s],size[s],allow[s]))
                continue
            if p==previous[s] and (mode not in ('rejoin','refill') or p is None):
                continue
            previous[s]=p
            cancel=early if mode=='fast_cancel' else done
            actions.append((cancel,gen,0,s,p,size[s]))
            if p is not None:
                actions.append((done,gen,1,s,p,size[s]))
    actions.sort()
    last_cancel=[-1,-1]
    preserved=set()
    i=0
    def apply(action):
        at,g,add,s,p,n=action[:6]
        if mode in ('cycle','net'):
            permitted=action[6] if not ledger.q else unwind_side(ledger.q,s)
            if orders[s] and permitted and orders[s][0]==p and (
                    not ledger.q or orders[s][2]<=abs(ledger.q)):
                return
            if orders[s]:
                stats['cancels']+=1
            orders[s]=None
            if not permitted:
                return
            # A minimum lot that would cross flat needs an independent
            # opening signal for its residual, even when reducing inventory.
            if ledger.q and abs(ledger.q)<n and not (mode=='net' and action[6]):
                stats['dust_cuts']+=1
                return
            last_cancel[s]=g
            add=1
        if not add:
            if mode=='refill' and orders[s] and orders[s][0]==p:
                preserved.add((s,g))
                return
            last_cancel[s]=g
            if orders[s]:
                stats['cancels']+=1
            orders[s]=None
            return
        if (s,g) in preserved:
            preserved.remove((s,g))
            return
        if last_cancel[s]!=g:
            stats['superseded']+=1
            return
        j=bisect_right(times,at)-1
        if j<0 or (not passive and books[j][2][s]!=p):
            stats['unmatched_touch']+=1
            return
        touch=books[j][2]
        direction=2*s-1
        if direction*(p-touch[1-s])>=0:
            stats['post_only_reject']+=1
            return
        if orders[1-s] and (p-orders[1-s][0])*(1-2*s)<=0:
            stats['self_cross']+=1
            return
        relative=direction*(p-touch[s])
        ahead=books[j][3][s]
        if relative<0:
            # Off-touch depth at acceptance is unobserved. In the
            # conservative service scenario only a through print can fill.
            ahead=None
            stats['deep']+=1
        elif relative>0:
            ahead=0
            stats['inside']+=1
        orders[s]=[p,0 if front else ahead,n,g]
        stats['joins']+=1

    for t,s,p,n in trades:
        at=t+(MS-1 if late else 0)
        if at>=end:
            break
        while i<len(actions) and actions[i][0]<at:
            apply(actions[i])
            i+=1
        order=orders[s]
        if not order or not n:
            continue
        price,ahead,left,g=order
        if (p-price)*(2*s-1)<0:
            stats['through_prints']+=1
        fill=consume(order,s,p,n,sweep)
        if fill:
            ledger.fill(at,s,price,fill,g)
            if p!=price:
                stats['through_lots']+=fill
            stats['fills']+=1
            stats['lots']+=fill
            if not order[2]:
                orders[s]=None
    while i<len(actions) and actions[i][0]<end:
        apply(actions[i])
        i+=1
    stats['end_orders']=sum(bool(x) for x in orders)
    m=ledger.mark(end,sum(books[bisect_right(times,end)-1][2]))
    if stats['lots']!=2*m['completed']+m['open_lots']:
        raise ValueError('lost fill responsibility')
    final=books[bisect_right(times,end)-1]
    side=int(ledger.q>0)
    m['liquidation_at_touch']=((ledger.cash+ledger.q*final[2][side])/100000
                               if abs(ledger.q)<=final[3][side] else None)
    m['oldest_open_ns']=end-ledger.open[0][1] if ledger.open else None
    m['end_order_lots']=sum(o[2] for o in orders if o)
    return dict(**stats,**m),ledger.exits


def run(root,limits):
    _,hi=calibration(root)
    recv=[] if (root/'data/native.tsv').exists() else None
    books,trades=read_market(root,hi,recv)
    with (root/'stream.jsonl').open() as f:
        if json.loads(next(f))['data']['s']!='ETHUSDC':
            raise ValueError('wrong symbol')
    plan=list(commands(books,recv,limits))
    variants={'keep':(plan,'keep'),'rejoin':(plan,'rejoin')}
    variants['refill']=(plan,'refill')
    variants['cycle']=(plan,'cycle')
    if recv:
        variants['fast_cancel']=(plan,'fast_cancel')
    if (root/'data/conditional.jsonl').exists():
        for k,v in signals(root,hi).items():
            variants[k]=(v,'keep')
            if k!='covered':
                variants[k+'_cycle']=(v,'cycle')
    out={}
    with Path('operating',root.name+'.csv').open('w') as f:
        print('variant,late,front,sweep,ns,lots,decision_gap',file=f)
        for k,(p,mode) in variants.items():
            for front in (False,True):
                for late in (False,True):
                    for sweep in (False,True):
                        r,exits=replay(books,trades,p,mode,late,front,sweep)
                        out[f'{k}{int(front)}{int(late)}{int(sweep)}']=r
                        for row in exits:
                            print(k,int(late),int(front),int(sweep),*row,sep=',',file=f)
    Path('operating',root.name+'.json').write_text(json.dumps(out,indent=2))
    print(root,flush=True)


if __name__=='__main__':
    limits=json.loads(Path(sys.argv[1]).read_text().splitlines()[0])[1]['contract']['limits']
    if limits['symbol']!='ETHUSDC' or limits['units']!=dict(price_decimals=2,quantity_decimals=3,tick=1,lot=1):
        raise ValueError('unknown contract')
    for name in sys.argv[2:]:
        run(Path(name),limits)

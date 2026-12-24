"""Public service accounting only. No private executions or learned returns."""
from bisect import bisect_right
from decimal import Decimal
from itertools import islice, groupby
from pathlib import Path
import json
import sys
if __package__:
    from .matching import calibration, MS
else:
    from matching import calibration, MS

def exact(value, scale):
    v=Decimal(value)*scale
    if not v.is_finite() or v!=int(v) or v<0:
        raise ValueError('off grid')
    return int(v)

def read(root):
    _,upper=calibration(root)
    with (root/'header').open() as f:
        contract=json.loads(next(f))[1]['contract']
    limits=contract['limits']
    if (limits['symbol'],limits['units'],contract['multiplier_numerator'],contract['multiplier_denominator'])!=(
        'ETHUSDC',dict(price_decimals=2,quantity_decimals=3,tick=1,lot=1),1,1):
        raise ValueError('unknown contract')
    books,trades=read_market(root,upper)
    return books,trades,limits

def read_market(root,upper,receipts=None):
    books=[]; trades=[]
    with (root/'wire10.tsv').open() as wire,(root/'data10/stages.tsv').open() as stages:
        for line,stage in zip(wire,islice(stages,2,None),strict=True):
            now=int(stage.split()[4])
            _,_,t,k,b,a,B,A,m,p,q,nq=line.split()
            t=int(t)*MS
            if k=='bookTicker':
                if books and t<books[-1][0]: raise ValueError('ticker order')
                if receipts is not None:
                    receipts.append(int(line.split()[0])+upper)
                books.append((t,now+upper,(exact(a,100),exact(b,100)),(exact(A,1000),exact(B,1000))))
            elif k=='aggTrade':
                if trades and t<trades[-1][0]: raise ValueError('trade order')
                if nq=='-' or Decimal(nq)>Decimal(q) or m not in ('0','1'): raise ValueError('unknown print')
                trades.append((t,int(m),exact(p,100),exact(nq,1000)))
    return books,trades

def outcomes(prices, changes, prints, ready, served, ahead, lots, terminal):
    """All interleavings preserving both feed orders.

    Only a pre-existing generation can serve in the current millisecond.
    A changed leg resets at the next cut. An unchanged leg consumes the
    same volume in every path. Hence the next cut has a unique queue state.
    """
    # The column indexes the number of completed price changes. Same-price
    # quantity updates cannot change this proxy's fixed entry rank.
    states = [set() for _ in prices]
    states[0].add((0, 0, 0, 0, 0, 0, 0))
    for t, side, p, n in prints:
        eligible = t > ready[side] and p == prices[0][side]
        volume = served[side]
        if eligible:
            served[side] += n
        prior = set()
        for j, px in enumerate(prices):
            prior.update(states[j])
            if not eligible or j >= changes[side]:
                states[j] = prior.copy()
                continue
            def fill(a, size):
                return min(size, max(0, volume+n-a))-min(size, max(0, volume-a))
            take = fill(ahead[side], lots[side])
            sign = 2*side-1
            unit = sign*(terminal-2*p)
            delta = (sign*take, take*p, unit*take, sign*take*(sum(px)-2*p),
                     int(take>0), unit*(fill(ahead[side], lots[side]+1)-take),
                     unit*(fill(0, lots[side])-take))
            states[j] = {tuple(x+y for x,y in zip(row,delta)) for row in prior}
    return set().union(*states)


class InventoryPaths:
    """Exact coordinate extrema conditional on terminal inventory.

    Different histories can merge only when both the carried position and
    the continuing FIFO state agree. The latter is deterministic at the end
    of a millisecond under the single-entry generation convention.
    """
    def __init__(self):
        self.states={0:(0,0,0,0)}
        self.at=None

    def step(self,t,paths):
        if self.at is not None and t<self.at:
            raise ValueError('nonmonotone execution clock')
        if not paths:
            raise ValueError('missing attribution')
        # Compress only histories with identical net inventory change.
        flows={}
        for row in paths:
            d,v=row[0],row[2]
            lo,hi=flows.get(d,(v,v))
            flows[d]=min(lo,v),max(hi,v)
        if flows=={0:(0,0)}:
            return
        dt=0 if self.at is None else t-self.at
        next_states={}
        for q,(lo,hi,rl,rh) in self.states.items():
            risk=q*q*dt
            for d,(a,b) in flows.items():
                k=q+d
                candidate=(lo+a,hi+b,rl+risk,rh+risk)
                old=next_states.get(k)
                if old is None:
                    next_states[k]=candidate
                else:
                    next_states[k]=(min(old[0],candidate[0]),max(old[1],candidate[1]),
                                    min(old[2],candidate[2]),max(old[3],candidate[3]))
        self.states=next_states
        self.at=t

    def report(self,t):
        dt=0 if self.at is None else t-self.at
        if dt<0:
            raise ValueError('negative terminal exposure')
        first=min(v[2]+q*q*dt for q,v in self.states.items())
        last=max(v[3]+q*q*dt for q,v in self.states.items())
        flat=self.states.get(0)
        return dict(reachable_positions=len(self.states),
                    lot2_seconds=[first/1e9,last/1e9],
                    flat_usdc=None if flat is None else [x/200000 for x in flat[:2]],
                    flat_lot2_seconds=None if flat is None else [x/1e9 for x in flat[2:]])


def account(books, trades, limits):
    frontier=InventoryPaths()
    if not 0 < limits["min_quantity"] <= limits["max_quantity"]:
        raise ValueError("invalid quantity limits")
    last = min(books[-1][0], trades[-1][0])
    if last <= books[0][0]:
        raise ValueError('no common support')
    terminal = sum(books[bisect_right(books,last,key=lambda b:b[0])-1][2])
    if any(b[2][1] >= b[2][0] or min(b[2]+b[3]) <= 0 for b in books):
        raise ValueError('invalid touch')
    ready, served, ahead, lots = ([0,0] for _ in range(4))
    current = (None,None)
    i = ambiguous = tied = 0
    bounds = [[0,0] for _ in range(8)]

    def install(row):
        nonlocal current
        tx, done, px, qty = row
        for s in (0,1):
            if current[s] == px[s]:
                continue
            ready[s] = max(tx,done)
            ahead[s], served[s] = qty[s], 0
            lots[s] = max(limits['min_quantity'],
                          -(-limits['min_notional_product_atoms']//px[s]))
            if lots[s] > limits['max_quantity']:
                raise ValueError('no legal lot')
        current = px

    for t, prints in groupby(trades, key=lambda r:r[0]):
        if t >= last:
            break
        while i < len(books) and books[i][0] < t:
            install(books[i])
            i += 1
        prices = [current]
        changes = [len(books)+1]*2
        end = i
        while end < len(books) and books[end][0] == t:
            px = books[end][2]
            end += 1
            if px != prices[-1]:
                for s in (0,1):
                    if px[s] != prices[-1][s]:
                        changes[s] = min(changes[s],len(prices))
                prices.append(px)
        paths = outcomes(prices,changes,prints,ready,served,ahead,lots,terminal)
        frontier.step(t,paths)
        tied += len(prices)>1
        ambiguous += len({v[2] for v in paths})>1
        for bound, values in zip(bounds,zip(*(v+(v[2]-v[3],) for v in paths)),strict=True):
            bound[0] += min(values)
            bound[1] += max(values)
        while i < end:
            install(books[i])
            i += 1
    names = ('position_lots','turnover_usdc','marked_usdc','spread_usdc',
             'prints','extra_lot_delta','front_delta','holding_usdc')
    units = (1,100000,200000,200000,1,200000,200000,200000)
    return dict(inventory=frontier.report(last),tied_ms=tied, ambiguous_cash_ms=ambiguous,
                **{k:[x/u for x in pair] for k,pair,u in zip(names,bounds,units)})


if __name__=='__main__':
    for path in sys.argv[1:]:
        print(path,json.dumps(account(*read(Path(path)))))

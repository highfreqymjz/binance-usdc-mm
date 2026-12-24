"""Validate the production reader's native capture and export aligned research labels.

Preserve socket order. Before the first overlapping depth update the snapshot is
not a certified book. The reader may acquire a suffix after the study stop.
"""
import argparse
from collections import Counter, defaultdict
from decimal import Decimal
import json
from pathlib import Path
import numpy as np


def bridge(snapshot, update, ready):
    if update['u'] < snapshot:
        if ready:
            raise ValueError("depth regressed")
        return False
    if (update['pu'] != snapshot if ready else update['U'] > snapshot):
        raise ValueError("missing depth bridge or parent")
    return True


def ticks(price):
    value = Decimal(price) * 100
    if value != int(value):
        raise ValueError("ETHUSDC off tick")
    return int(value)


def audit(root):
    data = root / 'data'
    stats = defaultdict(list)
    counts = Counter()
    first = None
    ready = False
    last_trade = None
    with (data/'native.tsv').open() as frames, (data/'stages.tsv').open() as stages, (data/'visibility.tsv').open() as seen, \
            (root/'wire10.tsv').open('w') as wire, (root/'stream.jsonl').open('w') as raw, \
            (root/'timed.tsv').open('w') as timed, (root/'data10/visibility.tsv').open('w') as visibility, \
            (root/'data10/stages.tsv').open('w') as trace:
        for idx, (stage, timing) in enumerate(zip(stages,seen,strict=True)):
            at, wall, decoded, line = next(frames).split('\t',3)
            at, wall, decoded = map(int,(at,wall,decoded))
            start, prepared, applied, committed, done, seq, bid, ask, covered = map(int,stage.split())
            read, visible, *_ = map(int,timing.split())
            if not at <= decoded <= read <= start == visible <= prepared <= applied <= committed <= done:
                raise ValueError('noncausal stage timestamps')
            payload = json.loads(line)
            if idx == 0:
                u = payload['lastUpdateId']
                books = [{ticks(p): q for p,q in payload[k]} for k in ('bids','asks')]
                visibility.write(timing)
                trace.write(stage)
                continue
            d = payload['data']
            kind = d['e']
            if d['s'] != 'ETHUSDC':
                raise ValueError('wrong contract')
            if kind == 'depthUpdate' and bridge(u,d,ready):
                u = d['u']
                for book,key in zip(books,'ba'):
                    for price,qty in d[key]:
                        px = ticks(price)
                        if Decimal(qty):
                            book[px] = qty
                        else:
                            book.pop(px,None)
                if (u,max(books[0]),min(books[1])) != (seq,bid,ask):
                    raise ValueError('best quote or sequence mismatch')
                if not ready:
                    first = idx
                    ready = True
                    trace.write(stage)
                    visibility.write(timing)
                    continue
            if not ready:
                continue
            counts[kind] += 1
            counts['covered'] += covered
            if kind == 'bookTicker':
                counts['ahead'] += d['u'] > u
            if kind == 'aggTrade':
                if last_trade is not None and d['a'] != last_trade+1:
                    raise ValueError('aggregate gap')
                last_trade = d['a']
            if kind != 'markPriceUpdate':
                stats[kind+'_publish'].append(d['E']-d['T'])
            stats[kind+'_arrival'].append((wall-d['E']*1000000)/1e6)
            for name,dt in [('reader',decoded-at),('queue',read-decoded),('clock',start-read),
                            ('preparation',prepared-start),('apply',applied-prepared),
                            ('commit',committed-applied),('lifecycle',done-committed),('total',done-at)]:
                stats[name].append(dt/1e6)
            trace.write(stage)
            visibility.write(timing)
            raw.write(line)
            print(at,wall,line,sep='\t',end='',file=timed)
            a=[d[i] for i in 'baBA'] if kind=='bookTicker' else [0]*4
            t=[int(d['m']),d['p'],d['q'],d.get('nq','-')] if kind=='aggTrade' else [0,0,0,'-']
            print(at,wall,d.get('T',d['E']),kind,*a,*t,file=wire)
        suffix = sum(1 for _ in frames)
    if first is None or not stats:
        raise ValueError('no bridged sample')
    return dict(counts=counts,prebridge=first-1,unapplied_suffix=suffix,
                percentiles_ms={k:np.percentile(v,[50,95,99,100]).tolist() for k,v in stats.items()})


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('root',type=Path)
    root = parser.parse_args().root
    (root/'data10').mkdir(exist_ok=True)
    print(json.dumps(audit(root),indent=2))

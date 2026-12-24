from pathlib import Path
p=Path('verification/stopped_book.py')
s=p.read_text().replace('from itertools import groupby','from itertools import groupby, islice')
s=s.replace('def study(root):','''def pair_exits(rows):
    """Condition each origin independently on public strict excess.
    Only later BBO spells observed after publication can serve inventory.
    Do not impute cash for right-censored exposure.
    """
    by_side = [[r for r in rows if r['side']==s and r['strict']] for s in (0,1)]
    for row in rows:
        row.update(exit_ticks=None,exit_duration_ms=None,exit_fraction=None,exit_generations=None)
        if not row['strict']:
            continue
        opposite=by_side[1-row['side']]
        start=max(row['stop'],row['excess_seen'])
        left=total=row['excess_lots']
        if total<=0:
            raise ValueError('empty strict excess')
        cash=generations=0
        idx=bisect_right(opposite,start,key=lambda r:r['origin'])
        for leg in islice(opposite,idx,None):
            v=min(left,leg['excess_lots'])
            cash+=v*(2*row['side']-1)*(leg['price_ticks']-row['price_ticks'])
            left-=v
            generations+=1
            if not left:
                row.update(exit_ticks=cash/total,exit_duration_ms=(leg['excess_seen']-row['origin'])/MS)
                break
        row.update(exit_fraction=(total-left)/total,exit_generations=generations)


def study(root):''')
s=s.replace('    lo,hi=calibration(root)', '''    with (root/'data10/stages.tsv').open() as stages:
        completed=[int(line.split()[4]) for line in islice(stages,2,None)]
    if len(completed)!=len(events) or any(a>b for a,b in zip(completed,completed[1:])):
        raise ValueError('invalid Core completion clock')
    events=[(done,v,jump) for done,(_,v,jump) in zip(completed,events,strict=True)]
    lo,hi=calibration(root)''')
s=s.replace('            rows.append(dict(stale=', '''            seen_excess=max((seen for u,seen,side,p,v in prints
                             if u<stop and side==s and p==price and seen>t and v>0),default=None)
            lots=max(Decimal(0),strict-depth[s])*1000
            if lots!=int(lots):
                raise ValueError('off-lattice ETH volume')
            rows.append(dict(price_ticks=price,excess_lots=int(lots),excess_seen=seen_excess,stale=''')
s=s.replace('    report=dict(scored=', '''    pair_exits(rows)
    report=dict(scored=''')
p.write_text(s)

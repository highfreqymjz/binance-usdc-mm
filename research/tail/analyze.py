"""Summaries with paired exclusions. Minutes are influence diagnostics, not iid draws."""
from pathlib import Path
import csv,sys
from statistics import fmean
from collections import defaultdict
from math import fsum
base=Path(__file__).parent

def avg(x):
    return fmean(x) if x else None

def ratio(a,b):
    return a/b if b else None

def gain(new,old):
    return 100*(1-new/old) if old else None

def effect(rows):
    out=dict(n=len(rows))
    for k in ['visible_touch','fresh_touch','touch','native_lower_touch','native_upper_touch',
              'visible_cross','fresh_cross','cross','native_lower_cross','native_upper_cross','full','native_late']:
        out[k]=sum(r[k] for r in rows)
    out['stale_volume']=fsum(r['visible_qty']-r['fresh_qty'] for r in rows)
    out['late_volume']=fsum(r['qty']-r['fresh_qty'] for r in rows)
    out['total_volume']=fsum(r['qty'] for r in rows)
    out['excess_volume']=fsum(r['excess'] for r in rows)
    out['largest_excess_share']=ratio(max((r['excess'] for r in rows),default=0),out['excess_volume'])
    for k in ['before','post','native_post_lo','native_post_hi','native_tied','adverse','native_edge_native']:
        out[k]=avg([r[k] for r in rows if r['cross']])
    out['base_move']=avg([r['move'] for r in rows])
    out['touch_move']=avg([r['move'] for r in rows if r['touch']])
    for group in ['active','quiet']:
        selected=[r for r in rows if (r['hawkes_flow']>r['mean_flow'])==(group=='active') and r['touch']]
        visible=[r for r in rows if (r['hawkes_flow']>r['mean_flow'])==(group=='active') and r['visible_touch']]
        out[group+'_visible_edge']=ratio(fsum(r['edge']*r['visible_qty'] for r in visible),fsum(r['visible_qty'] for r in visible))
        out[group+'_n']=len(selected)
        out[group+'_edge']=ratio(fsum(r['native_edge_native']*r['qty'] for r in selected),fsum(r['qty'] for r in selected))
        out[group+'_equal']=avg([r['native_edge_native'] for r in selected])
    return out

def sensitivities(rows,ms):
    start=min(r['start'] for r in rows)
    for k in ('qty','excess','touch','cross','adverse','post','release_ms','wait_ms','full','depletion'):
        for criterion in (['mse','crps'] if k in ('qty','excess','release_ms') else ['mse']):
            for add,prior in [('joint','recent'),('volume','recent'),('marked','joint'),('marked','volume')]:
                losses=defaultdict(lambda:[0.,0.])
                count=0
                for r in rows:
                    if r[k] is None or r[add+'_'+k] is None or r[prior+'_'+k] is None:
                        continue
                    count+=1
                    pair=losses[(r['start']-start)//60000000000]
                    for i,m in enumerate((add,prior)):
                        pair[i]+=r[m+'_'+k+'_crps'] if criterion=='crps' else (r[m+'_'+k]-r[k])**2
                x=fsum(v[0] for v in losses.values())
                y=fsum(v[1] for v in losses.values())
                left=[gain(x-a,y-b) for a,b in losses.values() if y>b]
                yield dict(ms=ms,target=k,criterion=criterion,add=add,prior=prior,n=count,
                           gain=gain(x,y),low=min(left,default=None),high=max(left,default=None))

def save(path,rows):
    with path.open('w') as f:
        w=csv.DictWriter(f,fieldnames=list(rows[0]))
        w.writeheader()
        w.writerows(rows)

for name in sys.argv[1:]:
    p=base/name
    effects=[]; delta=[]
    for ms in (250,1000,5000):
        with (p/f'forecast{ms}.csv').open() as f:
            rows=[{k:(int(v) if k=='start' else float(v)) if v else None for k,v in row.items()} for row in csv.DictReader(f)]
        for side in ('both','ask','bid'):
            selected=[r for r in rows if side=='both' or r['side']==int(side=='bid')]
            effects.append(dict(ms=ms,side=side,**effect(selected)))
        delta.extend(sensitivities(rows,ms))
    save(p/'effects.csv',effects)
    save(p/'increment.csv',delta)

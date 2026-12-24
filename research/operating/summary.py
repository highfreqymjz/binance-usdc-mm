"""Aggregate only like-for-like tapes, reopening at flat on each one."""
from pathlib import Path
from itertools import product
import csv,json
root=Path(__file__).parent
data={p.stem:json.loads(p.read_text()) for p in root.glob('*.json') if '-' not in p.name}
assert len(data)==14
with (root/'summary.csv').open('w') as f:
    out=csv.writer(f)
    fields=['marked','closed','open_mark','lots','completed','multi','open_lots','turnover','through_lots','end_order_lots','dust_cuts','unmatched_touch','exposure']
    out.writerow(['action','reference','scenario','tapes','increment','better','positive','flat','touch_complete','touch_marked',*fields])
    for key,ref in [('keep','keep'),('refill','keep'),('rejoin','keep'),('fast_cancel','keep'),('cycle','keep'),('covered','covered'),('state','covered'),('initial','state'),('evolving','initial'),('state_cycle','state'),('initial_cycle','state_cycle'),('evolving_cycle','initial_cycle')]:
        for bits in product('01',repeat=3):
            suffix=''.join(bits)
            rows=[]
            for name,d in data.items():
                if key not in ('keep','refill','rejoin','fast_cancel','cycle') and 'evolving000' not in d:
                    continue
                if key+suffix not in d:
                    assert name in ('seven','second') and key=='fast_cancel'
                    continue
                r=d[key+suffix]
                assert abs(r['marked']-r['closed']-r['open_mark'])<1e-9
                assert r.get('lots',0)==2*r['completed']+r['open_lots']
                rows.append((r,d[ref+suffix]))
            delta=[r['marked']-b['marked'] for r,b in rows]
            touch=[r['liquidation_at_touch'] for r,b in rows if r['liquidation_at_touch'] is not None]
            out.writerow([key,ref,suffix,len(rows),round(sum(delta),8),sum(x>0 for x in delta),sum(r['marked']>0 for r,b in rows),sum(r['position']==0 for r,b in rows),len(touch),round(sum(touch),8) if len(touch)==len(rows) else '',*[round(sum(r.get(k,0) for r,b in rows),8) for k in fields]])
print('checked paths',sum(map(len,data.values())))

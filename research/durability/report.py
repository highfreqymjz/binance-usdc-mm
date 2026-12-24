from pathlib import Path
from itertools import product
import json,csv
root=Path(__file__).parent
docs={p.stem:json.loads(p.read_text()) for p in root.glob('*.json')}
assert len(docs)==13
with (root/'results.csv').open('w') as f:
    w=csv.writer(f)
    w.writerow('name scenario tapes positive marked closed open turnover bp completed through total minus_best minus_top2 better_than_pooled'.split())
    for name in ('initial','pooled','adaptive','curve','wide_first','wide_mean'):
        matched=[d for d in docs.values() if d['response'].get(name) is not None]
        m=[d['response'][name] for d in matched]
        n=sum(r['n'] for r in m)
        cost=sum(r['cost']*r['n'] for r in m if r['n'])/n
        print(name,len(m),n,cost,sum(r['excess'] for r in m)/n,sum(r['excess']>0 for r in m))
        for bits in product('01',repeat=3):
            suffix=''.join(bits)
            paths=[d['paths'][name+suffix] for d in matched]
            def total(k):return sum(r.get(k,0) for r in paths)
            vals=sorted(r['marked'] for r in paths)
            assert all(abs(r['marked']-r['closed']-r['open_mark'])<1e-9 for r in paths)
            better=sum(r['marked']>d['paths']['pooled'+suffix]['marked'] for r,d in zip(paths,matched))
            v=total('marked')
            w.writerow([name,suffix,len(paths),sum(x>0 for x in vals),*[round(x,6) for x in
                (v,total('closed'),total('open_mark'),total('turnover'),v*1e4/total('turnover') if total('turnover') else float('nan'),total('completed'),total('through_lots'),total('lots'),v-max(vals),v-sum(vals[-2:]),better)]])
with (root/'stress.csv').open('w') as f:
    w=csv.writer(f)
    w.writerow('scenario policy n marked closed turnover complete_touch touch_gross open_lots end_order_lots fee_capacity_bp paired_wins_vs_wide_mean paired_wins_vs_initial_width'.split())
    matched=[d['paths'] for d in docs.values() if d['response']['curve'] is not None]
    for bits in product('01',repeat=3):
        k=''.join(bits)
        for name in ('adaptive','wide_mean','wide_first','curve'):
            paths=[d[name+k] for d in matched]
            touch=[p['liquidation_at_touch'] for p in paths if p['liquidation_at_touch'] is not None]
            def sumkey(key):return round(sum(p[key] for p in paths),8)
            def wins(v):return sum(p['marked']>d[v+k]['marked'] for d,p in zip(matched,paths))
            full=len(touch)==len(paths)
            w.writerow([k,name,len(paths),sumkey('marked'),sumkey('closed'),sumkey('turnover'),len(touch),round(sum(touch),8) if full else None,sumkey('open_lots'),sumkey('end_order_lots'),round(sum(touch)*1e4/sumkey('turnover'),6) if full and sumkey('turnover') else None,wins('wide_mean'),wins('wide_first')])
print('paths',sum(len(d['paths']) for d in docs.values()))

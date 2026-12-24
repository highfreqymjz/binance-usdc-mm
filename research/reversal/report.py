from pathlib import Path
import csv,json
root=Path(__file__).parent
ds={f.stem:json.loads(f.read_text()) for f in root.glob('*.json')}
assert len(ds)==13
def report(ds,name):
    with (root/name).open('w') as f:
        w=csv.writer(f)
        fields='marked closed open_mark turnover lots completed open_lots through_lots exposure'.split()
        w.writerow(['policy','positive','flat','break_even_bp',*fields])
        for key in sorted(next(iter(ds.values()))['paths']):
            rows=[d['paths'][key] for d in ds.values()]
            vals=[round(sum(r.get(k,0) for r in rows),8) for k in fields]
            assert all(r['completed']*2+r['open_lots']==r.get('lots',0) for r in rows)
            w.writerow([key,sum(r['marked']>0 for r in rows),sum(not r['position'] for r in rows),
                        round(10000*vals[0]/vals[3],5) if vals[3] else '',*vals])
if __name__=='__main__':
    report(ds,'results.csv')
    other={p.stem:json.loads(p.read_text()) for p in (root.parent/'passive').glob('*.json')}
    assert ds.keys()==other.keys()
    report(other,'../passive/results.csv')
    adjusted={p.stem:json.loads(p.read_text()) for p in (root.parent/'impact').glob('*.json')}
    assert ds.keys()==adjusted.keys()
    report(adjusted,'../impact/results.csv')
    with (root/'paired.csv').open('w') as f:
        w=csv.writer(f)
        w.writerow(['tape','delta','impact','crossings','scenario','touch','AS','adjusted','adjusted_closed','adjusted_open','turnover','lots','through','open_lots'])
        for k,r in adjusted.items():
            for name,m in r['paths'].items():
                base=other[k]['paths']
                w.writerow([k,r['delta'],r['impact'],r['crossings'],name,base[name.replace('adjusted','touch')]['marked'],base[name.replace('adjusted','as_limit')]['marked'],m['marked'],m['closed'],m['open_mark'],m['turnover'],m.get('lots',0),m.get('through_lots',0),m['open_lots']])
    with (root/'sensitivity.csv').open('w') as f:
        w=csv.writer(f)
        w.writerow(['scenario','baseline','adjusted','paired_wins','gross_minus_best','gross_minus_best_two','excess_at_equal_turnover','through_fraction'])
        for scenario in sorted(next(iter(adjusted.values()))['paths']):
            vals=[r['paths'][scenario] for r in adjusted.values()]
            refs=[other[k]['paths'][scenario.replace('adjusted','as_limit')] for k in adjusted]
            gross=sum(r['marked'] for r in vals)
            base=sum(r['marked'] for r in refs)
            top=sorted(r['marked'] for r in vals)
            for m in vals+refs:
                assert abs(m['closed']+m['open_mark']-m['marked'])<1e-9
            w.writerow([scenario,base,gross,sum(r['marked']>s['marked'] for r,s in zip(vals,refs)),gross-top[-1],gross-sum(top[-2:]),gross-base*sum(r['turnover'] for r in vals)/sum(r['turnover'] for r in refs),sum(r.get('through_lots',0) for r in vals)/sum(r.get('lots',0) for r in vals)])

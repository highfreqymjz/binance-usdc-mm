"""Aggregate disjoint segments. Do not pool stress variants as observations."""
import csv, sys, math
from pathlib import Path
here=Path(__file__).parent
src=Path(sys.argv[1])
fields='segment policy lots through q roundtrip_lots pairs changed rejects rated flat_entries tail_lots mark closed residual touch edge markout_1s later tail paired_delta drawdown entry first_second recovery reverse area max_age'.split()
rows=[]
for f in sorted(src.glob('*.csv')):
    for data in csv.reader(f.open()):
        assert len(data)==len(fields)
        row=dict(zip(fields,data[:2]+[float(v) for v in data[2:]]))
        assert row['segment']==f.stem
        assert abs(row['mark']-row['closed']-row['residual'])<1e-8
        assert abs(row['mark']-sum(row[k] for k in ['edge','markout_1s','later']))<1e-8
        assert row['lots']==row['roundtrip_lots']*2+abs(row['q'])
        rows.append(row)
assert len({(r['segment'],r['policy']) for r in rows})==len(rows)
assert len(rows)==332
def save(name,items):
    with (here/name).open('w',newline='') as stream:
        w=csv.DictWriter(stream,fieldnames=list(items[0]),lineterminator='\n')
        w.writeheader();w.writerows(items)
save('segments.csv',rows)
agg=[]
for group in ['native','development','crossday']:
    for mode in sorted(set(r['policy'] for r in rows)):
        z=[r for r in rows if r['policy']==mode and ('native' if not r['segment'].isdigit() else 'development' if r['segment']=='202509' else 'crossday')==group]
        if not z:continue
        a=dict(group=group,policy=mode,n=len(z),positive=sum(x['mark']>0 for x in z),traded=sum(x['lots']>0 for x in z))
        for k in fields[2:]:
            v=[x[k] for x in z]
            a[k]=round(max(v) if k in ['max_age','drawdown'] else sum(v),8)
        a['drop_best']=round(a['mark']-max(x['mark'] for x in z),8)
        a['tail_abs_lots']=sum(abs(x['q']) for x in z)
        a['mark_ticks_per_lot']=round(a['mark']*1e5/a['lots'],4) if a['lots'] else ''
        agg.append(a)
save('summary.csv',agg)
if list(src.glob('*.scores')):
    fields='segment selected bucket trials qty signed_cross gross qty_lo qty_hi cross_lo cross_hi gross_lo gross_hi'.split()
    obs=[dict(zip(fields,data)) for f in sorted(src.glob('*.scores')) for data in csv.reader(f.open())]
    assert len(obs)==320
    save('forecasts.csv',obs)
    table=[]
    for group in ['native','development','crossday']:
        for selected in ['0','1','2','3']:
            for bucket in ['all','0','1','2','3']:
                z=[r for r in obs if r['selected']==selected and (bucket=='all' or r['bucket']==bucket)
                   and ('native' if not r['segment'].isdigit() else 'development' if r['segment']=='202509' else 'crossday')==group]
                a=dict(group=group,selected=selected,bucket=bucket)
                for k in fields[3:]:a[k]=round(sum(float(x[k]) for x in z),5)
                for k in ['qty','cross','gross']:assert a[k+'_lo']<=a[k+'_hi']
                table.append(a)
    save('calibration.csv',table)

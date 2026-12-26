import csv,sys
from pathlib import Path
from collections import defaultdict
src=Path(sys.argv[1]);out=Path(__file__).parent
def save(file,rows):
    with (out/file).open('w') as f:
        w=csv.DictWriter(f,list(rows[0]),lineterminator='\n');w.writeheader();w.writerows(rows)
data=[]
for f in sorted(src.glob('*.audit')):
    group='local' if not f.stem.isdigit() else 'development' if f.stem=='202509' else 'cross'
    for seg,mode,kind,tag,*xs in csv.reader(f.open()):
        assert seg==f.stem
        if kind=='cycle':
            fields='cycles lots closed residual area tail max_sec through peak drawdown'
        else:
            fields='signals lots complete pre_edge delta1 delta5 delta30 delta60 delta300 cases recover full both neither adverse rebound bad_full bad_both pnl60 tested neither_future exit_only recover_only joint_future brier_pool brier_state full_gain residual_gain rebound_gain stuck_gain'
        d=dict(group=group,segment=seg,mode=mode,tag=tag)
        d.update(zip(fields.split(),map(float,xs),strict=True))
        if kind=='cycle':
            for k in ('closed','residual','peak','drawdown'):d[k]=round(d[k]*1e-5,9)
            d['net']=round(d['closed']+d['residual'],9)
            assert d['tail']<=14 and 0<=d['through']<=d['lots']
        else:
            assert d['cases']==d['neither']+d['recover']+d['full']-d['both']
        data.append((kind,d))
assert len(data)==(20*10+6)*12
for kind in ('cycle','probe'):
    rows=[d for k,d in data if k==kind];save(kind+'s.csv',rows)
    by=defaultdict(list)
    for d in rows:by[d['group'],d['mode'],d['tag']].append(d)
    result=[]
    for (group,mode,tag),z in sorted(by.items()):
        assert len(z)==len(set(x['segment'] for x in z))==dict(local=14,cross=5,development=1)[group]
        row=dict(group=group,mode=mode,tag=tag,n=len(z))
        for k in list(z[0])[4:]:
            row[k]=round((max if k in ('max_sec','drawdown','peak') else sum)(x[k] for x in z),8)
        if kind=='cycle':
            row['traded']=sum(x['lots']>0 for x in z)
            row['positive']=sum(x['net']>0 for x in z)
            row['drop_best']=round(row['net']-max(x['net'] for x in z),8)
        elif row['tested']:
            for k in ('brier_pool','brier_state'):row[k]=round(row[k]/row['tested'],7)
            assert row['tested']==sum(row[k] for k in ('neither_future','exit_only','recover_only','joint_future'))
            assert row['pnl60']==row['full_gain']+row['residual_gain']
        elif row['complete']:
            for k in ['pre_edge','delta1','delta5','delta30','delta60','delta300']:
                row[k]=round(row[k]/row['complete'],5)
        result.append(row)
    save(kind+'_summary.csv',result)
fixed=[]
keys='lots mature edge movement mark'.split()
for f in sorted(src.glob('*.fixed')):
    group='local' if not f.stem.isdigit() else 'development' if f.stem=='202509' else 'cross'
    for seg,mode,*xs in csv.reader(f.open()):
        assert seg==f.stem and len(xs)==10
        for i,kind in enumerate(('same','through')):
            d=dict(group=group,segment=seg,mode=mode,kind=kind)
            d.update(zip(keys,map(float,xs[i*5:i*5+5])))
            assert d['edge']+d['movement']==d['mark']
            fixed.append(d)
assert len(fixed)==412
save('fixed_orders.csv',fixed)
by=defaultdict(list)
for d in fixed:by[d['group'],d['mode'],d['kind']].append(d)
summary=[]
for (group,mode,kind),z in sorted(by.items()):
    row=dict(group=group,mode=mode,kind=kind)
    for k in keys:row[k]=round(sum(d[k] for d in z)*(1 if k in keys[:2] else 1e-5),9)
    summary.append(row)
save('fixed_summary.csv',summary)

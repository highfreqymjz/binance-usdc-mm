"""Run python3 -B review.py /path/to/high-freq. Reads only public settled labels."""
from pathlib import Path
import sys, json, csv, math, subprocess
base=Path(sys.argv[1]).resolve()
repo=base/'binance-usdc-mm'
sys.path.insert(0,str(repo))
from verification.study_comparison import imbalance_forecasts,residual_forecasts
out=Path(__file__).parent
metrics=[]
sha=subprocess.check_output(['git','-C',str(repo),'rev-parse','HEAD'],text=True).strip()
for num in [15,16]:
    groups={h:[] for h in ('selected',50,100,250)}
    for line in (base/f'SOLUSDC-audit{num}'/'report10').open():
        for item in json.loads(line)['intervals']:
            groups['selected'].extend(item['selected_labels'])
            for r in item.get('probe_labels',[]):
                for h in (50,100,250):
                    if r['end_ns']-r['start_ns']==h*1000000:groups[h].append(r)
    for h,R in groups.items():
        R.sort(key=lambda r:r['start_ns'])
        assert all(r['start_ns']<r['end_ns']<=r['available_ns'] for r in R)
        for r,m in zip(R,imbalance_forecasts(R),strict=True):r.update(M1=m,M2=r['x'])
        for r,p in zip(R,residual_forecasts(R),strict=True):r['joint']=p
        with (out/f'{num}-{h}.csv').open('w') as f:
            w=csv.DictWriter(f,fieldnames=['start_ns','end_ns','available_ns','imbalance','y','M1','M2','joint'],extrasaction='ignore')
            w.writeheader();w.writerows(R)
        for mode in ('all','disjoint'):
            rows=[]
            for r in R:
                if mode=='all' or not rows or rows[-1]['end_ns']<=r['start_ns']: rows.append(r)
            S=[r for r in rows if r['joint'] is not None]
            def loss(key):return math.fsum((r['y']-(r[key] if key else 0))**2 for r in S)
            ref=loss(None)
            if not ref or not loss('M1'):continue
            g=[(r['y']-r['M1'])**2-(r['y']-r['joint'])**2 for r in S]
            worst=min(range(len(S)),key=g.__getitem__)
            m=dict(sha=sha,audit=num,H=h,scope=mode,n=len(S),moves=sum(r['y']!=0 for r in S),
                   M1_pct=100*(1-loss('M1')/ref),M2_pct=100*(1-loss('M2')/ref),
                   joint_pct=100*(1-loss('joint')/ref),increment_pct=100*(1-loss('joint')/loss('M1')),
                   delta_ticks2=math.fsum(g),worst_ticks2=g[worst],worst_ns=S[worst]['start_ns'],
                   rest_ticks2=math.fsum(g)-g[worst],max_change=max(abs(r['joint']-r['M1']) for r in S),
                   dynamic=sum(r.get('dynamic_ticks') is not None for r in S))
            metrics.append(m);print(*[round(x,4) if isinstance(x,float) else x for x in list(m.values())[1:12]],round(m['max_change'],4))
with (out/'summary.csv').open('w') as f:
    w=csv.DictWriter(f,fieldnames=metrics[0]);w.writeheader();w.writerows(metrics)

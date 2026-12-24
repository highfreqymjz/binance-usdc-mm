from verification.study_comparison import causal_prices
from pathlib import Path
import json, numpy as np,csv
root=Path(__file__).parent
R=sorted([r for l in (root/'report10').open() for a in json.loads(l)['intervals'] for r in a['selected_labels']],key=lambda r:r['start_ns'])
end=-1
for r,(m,j) in zip(R,causal_prices(R)):
 r.update(m=m,j=j,h=(r['end_ns']-r['start_ns'])/1e6,keep=r['start_ns']>=end)
 if r['keep']:end=r['end_ns']
 if j!=None:r['gain']=(r['y']-m)**2-(r['y']-j)**2
with (root/'selected_rows.csv').open('w') as f:
 w=csv.DictWriter(f,fieldnames=sorted(set().union(*(r.keys() for r in R))));w.writeheader();w.writerows(R)
print('horizon',np.percentile([r['h'] for r in R],[0,50,95,100]))
for k,S in [('all',R),('missing',[r for r in R if r['dynamic_ticks']==None]),('keep',[r for r in R if r['keep']]),('overlap',[r for r in R if not r['keep']])]:
 print(k,len(S),'moves',sum(bool(r['y']) for r in S),'M2sse',sum((r['x']-r['y'])**2 for r in S))
 S=[r for r in S if r['j']!=None]
 print('inc n',len(S),'gain',sum(r['gain'] for r in S),'SSE mid,M1,M2,j',[sum((r['y']-(r[t] if t else 0))**2 for r in S) for t in (None,'m','x','j')])
for r in sorted([r for r in R if 'gain' in r],key=lambda r:-abs(r['gain']))[:6]:print([r['keep'],r['dynamic_ticks']!=None],*[round(r[k],4) for k in ['h','m','x','j','y','gain']])
for h in ['selected',50,100,250]:
 d=json.load(open(root/f'{h}.json'));print(h,d['total']['incremental']['largest_delta'])
 for s in ['bid','ask']:
  m=d['adverse'][s]['incremental'];v=m['M1']['volume']
  print(s,v['consuming'],round(v['public_weighted_edge_ticks'],4),[(k,round(b['volume']['adverse_residual_ticks'],4)) for k,b in m.items()])

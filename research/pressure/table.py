import csv,json
from pathlib import Path
import numpy as np
from verification.study_pressure import auc
out=Path(__file__).parent
summary=[]
for panel in ('audit15','audit16','prior','holdout'):
 for ms in [250,1000]:
  p=out/panel/str(ms)
  if not p.with_suffix('.json').exists():continue
  d=json.loads(p.with_suffix('.json').read_text())
  print(panel,ms,d['usable'],d['origins'])
  if not d['usable']:continue
  rows=list(csv.DictReader(p.with_suffix('.csv').open()))
  def arr(k):return np.array([float(r[k]) if r[k] else np.nan for r in rows]).reshape(-1,2)
  for target in ['flow','decrease','jump']:
   y=arr('actual_'+target)
   total=y.sum(axis=1)
   mask=y[:,0]!=y[:,1]
   label=y[mask,0]>y[mask,1]
   s=dict(panel=panel,ms=ms,target=target,n=len(y),sided_n=int(mask.sum()))
   for k in ['mean','recent','hawkes','frozen','imb']:
    x=arr(k+'_'+target) if k!='imb' else arr('imb')
    u=x.sum(axis=1)
    if k!='imb':
     s[k+'_total_loss']=float(np.sum((u-total)**2))
     s[k+'_total_auc']=auc(u,total>0)
     s[k+'_loss']=float(np.sum((x-y)**2))
    s[k+'_side_auc']=auc((x[:,0]-x[:,1])[mask],label)
   for k in ['recent','hawkes','frozen']:
    for t in ['total_loss','loss']:
     s[k+'_'+t+'_skill']=100*(1-s[k+'_'+t]/s['mean_'+t]) if s['mean_'+t] else None
   summary.append(s)
   print(target, *[round(s[k],3) if s[k]!=None else '-' for k in ('hawkes_total_loss_skill','recent_total_loss_skill','hawkes_loss_skill','recent_loss_skill','hawkes_total_auc','recent_total_auc','hawkes_side_auc','recent_side_auc','imb_side_auc')])
  for k in ['bid','ask']:
   x=d[k]
   print(k,*[round(x['touch_auc'][u] or 0,3) for u in ['hawkes_flow','recent_flow','imb']],[(x[u]['consumed'],round(x[u]['weighted_edge'] or 0,3)) for u in ['flow_above','flow_other','jump_above','jump_other']])
with (out/'summary.csv').open('w') as f:
 w=csv.DictWriter(f,fieldnames=summary[0]);w.writeheader();w.writerows(summary)

"""Fit on three earlier sessions only. No intercept penalty or score clipping."""
import csv, numpy as np
from pathlib import Path
from verification.study_pressure import auc
base=Path(__file__).parent
def sample(panel,h,task):
    X=[];Y=[];W=[]
    for r in csv.DictReader((base/panel/f'{h}.csv').open()):
        if not r['qty']: continue
        v=float(r['qty'])
        hit=v>0
        if task=='conditional' and not hit:continue
        y={'hit':float(hit),'jump':float(float(r['actual_jump'])>0),
           'conditional':float(r['edge']),'flow':float(r['actual_flow'])}[task]
        X.append([1.,float(r['side']),float(r['imb'])]+[float(r[method+'_'+k])/float(r['mean_'+k])-1.
            for method in ['recent','hawkes'] for k in ['flow','decrease','jump']])
        Y.append(y);W.append(v)
    return np.array(X),np.array(Y),np.array(W)
def evaluate(h,task,train,test):
    x,y,w=[np.concatenate(t) for t in zip(*(sample(p,h,task) for p in train))]
    X,Y,W=sample(test,h,task)
    pred=[]
    for n in [3,6,9]:
        coef,_,rank,_=np.linalg.lstsq(x[:,:n],y,rcond=None)
        if rank!=n:raise ValueError('unidentified feature set')
        pred.append(X[:,:n]@coef)
    out=dict(panel=test,h=h,task=task,n=len(Y))
    for k,v in zip(['book','recent','joint'],pred):
        out[k+'_loss']=np.sum((Y-v)**2)
        out[k+'_auc']=auc(v,Y>0)
        if task=='conditional':out[k+'_volume_loss']=np.sum(W*(Y-v)**2)
    for suffix in ('loss','volume_loss'):
        if 'recent_'+suffix in out:out['increment_'+suffix]=100*(1-out['joint_'+suffix]/out['recent_'+suffix])
    return out
old=['audit15','audit16','prior']
rows=[]
for panel in old+['holdout']:
    if not (base/panel/'250.csv').exists():continue
    for h in [250,1000]:
        for task in ['flow','hit','jump','conditional']:
            r=evaluate(h,task,[p for p in old if p!=panel],panel)
            rows.append(r)
            print(panel,h,task,r['n'],*[round(r.get(k,0),4) for k in ['book_auc','recent_auc','joint_auc','increment_loss','increment_volume_loss']])
with (base/'conditional.csv').open('w') as f:
    w=csv.DictWriter(f,fieldnames=sorted(set().union(*(r.keys() for r in rows))));w.writeheader();w.writerows(rows)

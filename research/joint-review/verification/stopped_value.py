"""Frozen previous session => independent event-stop public proxies. No private orders."""
import csv
import json
import sys
from pathlib import Path
import numpy as np
if __package__:
    from .queue_law import forecast, crps
    from .matching import latency
else:
    from queue_law import forecast, crps
    from matching import latency

BOOK=('depth','opposite','width')
FLOW=('trade_intensity','other_rate')
TAIL=('mark_mean','mark_tail','mark_excess')
CLOCK=('age_ms','silence_ms')
PANELS={'book':BOOK,'flow':BOOK+FLOW,'tail':BOOK+FLOW+TAIL,
        'visible':BOOK+TAIL+CLOCK,'joint':BOOK+TAIL+CLOCK+FLOW}
EVENTS=('touch','strict','inclusive')


def read(path):
    with path.open() as f:
        for line in csv.DictReader(f):
            def parse(k,x):
                if k in ('origin','stop'):
                    return int(x)
                if x in ('True','False'):
                    return int(x=='True')
                return float(x) if x else None
            row={k:parse(k,x) for k,x in line.items()}
            for key in EVENTS:
                row[key+'_value']=row[key]*row['edge']
            yield row


def evaluate(train,test):
    if max(r['stop'] for r in train)>=min(r['origin'] for r in test):
        raise ValueError('overlapping captures')
    # All decisions included, even if later found to have no strictly future prints.
    keys=('hidden','pending','excess','edge')+EVENTS+tuple(k+'_value' for k in EVENTS)
    scores={}
    for name,columns in PANELS.items():
        joint=[]
        for side in (0,1):
            a,b=([r for r in seq if r['side']==side] for seq in (train,test))
            preds=forecast(a,b,columns,keys,distributions=('pending','excess'))
            joint.extend(zip(b,preds,strict=True))
        result={}
        for k in ('hidden',)+EVENTS:
            result[k+'_brier']=float(np.mean([(p[k]-r[k])**2 for r,p in joint]))
        for k in ('pending','excess'):
            result[k+'_crps']=float(np.mean([crps(*p[k+'_law'],r[k]) for r,p in joint]))
        for k in EVENTS:
            y=np.array([r[k+'_value'] for r,_ in joint])
            direct=np.array([p[k+'_value'] for _,p in joint])
            product=np.array([p[k]*p['edge'] for _,p in joint])
            result[k]=dict(mse=float(np.mean((direct-y)**2)),independent_mse=float(np.mean((product-y)**2)),
                           zero_mse=float(np.mean(y*y)),positive=int((direct>0).sum()),
                           positive_events=sum(r[k] for (r,p),v in zip(joint,direct) if v>0),
                           signed_sum=float(y[direct>0].sum()),all_sum=float(y.sum()))
            for r,p in joint:
                r[name+'_'+k+'_forecast']=p[k+'_value']
        scores[name]=result
    return scores


if __name__=='__main__':
    train,test=map(lambda x:list(read(Path(x))),sys.argv[1:3])
    timing=latency(Path(sys.argv[3]))
    if timing['aggregate_id_gaps']:
        raise ValueError('aggregate ID gap')
    scores=evaluate(train,test)
    reverse=[r for r in test if r['reverse_observed'] is not None]
    result=dict(n=len(test),hidden=sum(r['hidden'] for r in test),scores=scores,timing=timing,
                reverse_n=len(reverse),reverse_done=sum(r['reverse_observed'] for r in reverse),
                reverse_missing=sum(r['inclusive'] for r in test)-len(reverse))
    with Path(sys.argv[4]).open('w') as f:
        out=csv.DictWriter(f,fieldnames=list(test[0]))
        out.writeheader()
        out.writerows(test)
    print(json.dumps(result,indent=2,allow_nan=False))

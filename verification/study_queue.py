"""Train only on preceding captures. Predictions are for visible paths."""
import csv
from pathlib import Path
from argparse import ArgumentParser
import numpy as np
if __package__:
    from .queue_law import KEYS, forecast, crps
    from .study_pressure import auc
else:
    from queue_law import KEYS, forecast, crps
    from study_pressure import auc

BOOK = ['depth','opposite','imb','spread']
EVENTS = ('flow','decrease','add','jump')
RECENT = BOOK+['recent_'+k for k in EVENTS]
MODELS = dict(history=[],book=BOOK,recent=RECENT,joint=RECENT+['hawkes_'+k for k in EVENTS])


def load(root, ms, fresh):
    with (root/f'{ms}.csv').open() as f:
        rows=[]
        for row in csv.DictReader(f):
            r={k:float(v) if v else None for k,v in row.items()}
            if fresh:
                r.update({k:r['fresh_'+k] for k in KEYS})
            rows.append(r)
        return rows


def save(path, rows):
    with path.open('w') as f:
        w=csv.DictWriter(f,fieldnames=list(rows[0]))
        w.writeheader()
        w.writerows(rows)


def evaluate(train, test, ms, panel, *, models=MODELS, keys=KEYS, distributions=(), parents=None):
    features=set().union(*models.values())
    rows=[]
    for side in (0,1):
        past=[r for r in train if r['side']==side and r['qty'] is not None and all(r[k] is not None for k in features)]
        future=[r for r in test if r['side']==side and all(r[k] is not None for k in features)]
        if not future:
            continue
        # Give the predictor only origin fields, never test labels.
        origins=[{k:r[k] for k in features} for r in future]
        for name, cols in models.items():
            for r, prediction in zip(future,forecast(past,origins,cols,keys,distributions=distributions),strict=True):
                for target in distributions:
                    values,mass=prediction.pop(target+'_law')
                    prediction[target+'_crps']=crps(values,mass,r[target])
                r.update({name+'_'+k:v for k,v in prediction.items()})
        rows.extend(future)
    scores=[]
    for side in ('both','ask','bid'):
        sub=[r for r in rows if side=='both' or r['side']==int(side=='bid')]
        for k in keys:
            pairs=[r for r in sub if r[k] is not None and all(r[m+'_'+k] is not None for m in models)]
            y=np.array([r[k] for r in pairs])
            line=dict(panel=panel,ms=ms,side=side,target=k,eligible=sum(r[k] is not None for r in sub),
                      n=len(y),actual=y.mean() if len(y) else None)
            for m in models:
                x=np.array([r[m+'_'+k] for r in pairs])
                line[m+'_mean']=x.mean() if len(x) else None
                line[m+'_loss']=np.mean((x-y)**2) if len(x) else None
                line[m+'_auc']=auc(x,y>0) if k in ('touch','cross','full') else None
                if k in distributions:
                    line[m+'_crps']=np.mean([r[m+'_'+k+'_crps'] for r in pairs]) if pairs else None
                else:
                    line[m+'_crps']=None
            for m,b in zip(list(models)[1:],models):
                if parents is not None and m in parents:
                    b=parents[m]
                base=line[b+'_loss']
                line[m+'_gain']=100*(1-line[m+'_loss']/base) if base else None
                scale=line[b+'_crps']
                line[m+'_crps_gain']=100*(1-line[m+'_crps']/scale) if scale else None
            scores.append(line)
    return rows,scores


if __name__=='__main__':
    p=ArgumentParser()
    p.add_argument('folders',nargs='+',type=Path)
    p.add_argument('--fresh',action='store_true')
    args=p.parse_args()
    prefix='fresh_' if args.fresh else ''
    if len(args.folders)<2 or len(set(x.resolve() for x in args.folders))!=len(args.folders):
        p.error('provide distinct chronological captures')
    scores=[]
    for h in (250,1000):
        train=[r for folder in args.folders[:-1] for r in load(folder,h,args.fresh)]
        out=args.folders[-1]
        rows,lines=evaluate(train,load(out,h,args.fresh),h,out.name)
        save(out/f'{prefix}forecast{h}.csv',rows)
        scores.extend(lines)
    save(out/(prefix+'score.csv'),scores)

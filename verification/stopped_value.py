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
                if k in ('origin','stop','excess_seen','exit_seen') and x:
                    return int(x)
                if x in ('True','False'):
                    return int(x=='True')
                return float(x) if x else None
            row={k:parse(k,x) for k,x in line.items()}
            for key in EVENTS:
                row[key+'_value']=row[key]*row['edge']
            yield row


def exit_energy(atoms,weights,actual):
    """Score the joint law conditional on observed completion.
    Transform each coordinate by the frozen training mid-rank. No test fit.
    """
    if any(v is None for v in actual) or not weights.sum():
        return None
    positive=weights>0
    w=weights[positive]/weights.sum()
    z=np.vstack((atoms[positive],actual))
    for j,ref in enumerate(atoms.T):
        grid=np.sort(ref)
        z[:,j]=(grid.searchsorted(z[:,j])+grid.searchsorted(z[:,j],side='right'))/(2*len(grid))
    x=z[:-1]
    d=np.linalg.norm(x[:,None]-x[None,:],axis=2)
    return float(w@np.linalg.norm(x-z[-1],axis=1)-0.5*w@(d@w))


def summarize_exits(test):
    """One paired law. Keep incomplete exits explicit in the probability mass.
    The exit prediction is conditional on completion, not an unconditional P&L.
    """
    report={}
    for side in (0,1):
        b=[r for r in test if r['side']==side]
        crossed=[r for r in b if r['strict']]
        full=[r for r in crossed if r['exit_ticks'] is not None]
        result=dict(n=len(b),strict=len(crossed),complete=len(full),
                    multigeneration=sum(r['exit_generations']>1 for r in full),
                    mean_exit_ticks=float(np.mean([r['exit_ticks'] for r in full])) if full else None,
                    median_ms=float(np.median([r['exit_duration_ms'] for r in full])) if full else None)
        for name in ('book','flow'):
            errors=[]
            selected=[]
            unresolved=0
            exit_errors=[]
            duration_errors=[]
            exposure_errors=[]
            for r in b:
                conditional=r[name+'_conditional']
                predicted=r[name+'_exit_given_completion']
                if predicted is not None and r['exit_ticks'] is not None:
                    exit_errors.append(abs(predicted-r['exit_ticks']))
                    duration_errors.append(abs(r[name+'_duration_ms']-r['exit_duration_ms']))
                    exposure_errors.append(abs(r[name+'_area']-r['exit_area_lot2_seconds']))
                if r['strict'] and conditional is not None:
                    errors.append((conditional-r['edge'])**2)
                if predicted is not None and predicted>0 and r['strict']:
                    if r['exit_ticks'] is None:
                        unresolved+=1
                    else:
                        selected.append(r['exit_ticks'])
            result[name]=dict(conditional_n=len(errors),
                conditional_mse=float(np.mean(errors)) if errors else None,
                positive_completed=len(selected),positive_unresolved=unresolved,
                completed_sum=sum(selected),paired_n=len(exit_errors),
                exit_mae=float(np.mean(exit_errors)) if exit_errors else None,
                duration_mae_ms=float(np.mean(duration_errors)) if duration_errors else None,
                area_mae=float(np.mean(exposure_errors)) if exposure_errors else None)
        report['bid' if side else 'ask']=result
    return report


def evaluate(train,test,*,with_exits=False):
    def maturity(r):
        if not with_exits:
            return r['stop']
        return max(r['stop'],r['excess_seen'] or 0,r['exit_seen'] or 0)
    if max(map(maturity,train))>=min(r['origin'] for r in test):
        raise ValueError('overlapping captures')
    # All decisions included, even if later found to have no strictly future prints.
    keys=('hidden','pending','excess','edge')+EVENTS+tuple(k+'_value' for k in EVENTS)
    if with_exits:
        for r in train:
            r['complete']=int(r['exit_ticks'] is not None)
            r['unresolved']=r['strict']-r['complete']
            if r['unresolved']<0 or any((r[k] is not None)!=bool(r['complete'])
                for k in ('exit_duration_ms','exit_area_lot2_seconds')):
                raise ValueError('inconsistent exit support')
    scores={}
    for name,columns in PANELS.items():
        joint=[]
        for side in (0,1):
            a,b=([r for r in seq if r['side']==side] for seq in (train,test))
            exit_keys=('unresolved','exit_ticks','exit_duration_ms','exit_area_lot2_seconds') if with_exits and name in ('book','flow') else ()
            preds=forecast(a,b,columns,keys+exit_keys,distributions=('pending','excess'),joint_keys=exit_keys[1:])
            joint.extend(zip(b,preds,strict=True))
        if exit_keys:
            for r,p in joint:
                hit=p['strict']
                r[name+'_hit']=hit
                r[name+'_conditional']=p['strict_value']/hit if hit else None
                r[name+'_exit_given_completion']=p['exit_ticks']
                r[name+'_unresolved_mass']=p['unresolved']
                r[name+'_duration_ms']=p['exit_duration_ms']
                r[name+'_area']=p['exit_area_lot2_seconds']
                atoms,weights=p['joint_atoms']
                if not np.isclose(weights.sum()+p['unresolved'],hit):
                    raise ValueError('inconsistent joint mass')
                r[name+'_exit_energy']=exit_energy(atoms,weights,[r[k] for k in exit_keys[1:]])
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
    scores=evaluate(train,test,with_exits=True)
    reverse=[r for r in test if r['reverse_observed'] is not None]
    result=dict(exits=summarize_exits(test),n=len(test),hidden=sum(r['hidden'] for r in test),scores=scores,timing=timing,
                reverse_n=len(reverse),reverse_done=sum(r['reverse_observed'] for r in reverse),
                reverse_missing=sum(r['inclusive'] for r in test)-len(reverse))
    with Path(sys.argv[4]).open('w') as f:
        out=csv.DictWriter(f,fieldnames=list(test[0]))
        out.writeheader()
        out.writerows(test)
    print(json.dumps(result,indent=2,allow_nan=False))

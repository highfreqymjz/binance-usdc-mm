"""Attribution on a frozen public forecast file. Time is in native event order."""
from itertools import groupby
from statistics import fmean
from pathlib import Path
import sys
import json
if __package__:
    from .stopped_value import read, EVENTS
else:
    from stopped_value import read, EVENTS


def survival(rows):
    """Product limit for opposite volume, with right-censoring and ties.
    A descriptive diagnostic only. Independent censoring is not established.
    """
    times=sorted((r['reverse_ms'],r['reverse_observed']) for r in rows
                 if r['reverse_observed'] is not None)
    at_risk=len(times)
    if not at_risk:
        return None
    remaining=1.
    last=area=0.
    median=None
    curve=[]
    for t, group in groupby(times,key=lambda r:r[0]):
        if t<0:
            raise ValueError('negative duration')
        group=list(group)
        done=sum(x[1] for x in group)
        area+=(t-last)*remaining
        remaining*=(at_risk-done)/at_risk
        if median is None and remaining<=.5:
            median=t
        curve.append((t,at_risk,done,len(group)-done,remaining))
        at_risk-=len(group)
        last=t
    return dict(observed=sum(x[1] for x in times),n=len(times),median_ms=median,
                restricted_mean_ms=area,end_ms=last,end_survival=remaining,curve=curve)


def decompose(rows,k):
    reached=[r for r in rows if r[k]]
    if not reached:
        return dict(n=len(rows),events=0)
    avg=lambda key:fmean(r[key] for r in reached)
    # Difference conditional on event is the selection component.
    unconditional=fmean(r['edge'] for r in rows)
    return dict(n=len(rows),events=len(reached),half=avg('width'),adverse=avg('adverse'),
                gross=avg('edge'),selection=avg('edge')-unconditional,
                per_origin=sum(r['edge'] for r in reached)/len(rows))


def attribution(rows):
    if not rows:
        raise ValueError('empty opportunity set')
    result={}
    for k in EVENTS:
        subsets=dict(all=rows,ask=[r for r in rows if r['side']==0],
                     bid=[r for r in rows if r['side']==1],
                     delayed=[r for r in rows if r['hidden']],
                     no_delayed=[r for r in rows if not r['hidden']],
                     positive=[r for r in rows if r['joint_'+k+'_forecast']>0])
        result[k]={key:decompose(rs,k) for key,rs in subsets.items()}
    result['reverse']=survival(rows)
    return result


if __name__=='__main__':
    print(json.dumps(attribution(list(read(Path(sys.argv[1])))),indent=2,allow_nan=False))

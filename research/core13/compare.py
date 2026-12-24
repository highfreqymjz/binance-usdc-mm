import json,statistics
from pathlib import Path
import numpy as np
from collections import defaultdict
def time_profile(root):
    times=defaultdict(list)
    with open(root/'data/native.tsv') as raw,open(root/'data/stages.tsv') as stages:
        for line in stages:
            at,wall,decoded,body=next(raw).split('\t',3)
            a,b,c,d,e,*_=map(int,line.split())
            times[int(at)//10**9].append([(c-b)/1e6,(e-int(at))/1e6])
    # Match full UTC seconds by exact frame count, equal weight per matched count.
    times.pop(min(times));times.pop(max(times))
    groups=defaultdict(list)
    for rows in times.values():groups[len(rows)].extend(rows)
    return groups
old,new=map(time_profile,[Path('../core12'),Path('.')])
common=set(old)&set(new)
print('exact shared fps counts',len(common))
for group in (old,new):
 print('frames',sum(len(group[k]) for k in common),'mean of within-count means apply/total ms',np.mean([np.mean(group[k],axis=0) for k in common],axis=0))
rows=list(map(json.loads,open('report')))
for k,v in rows[-1]['math_cost'].items():
 if v['calls']:print(k,v['calls'],round(v['total_ns']/1e9,4),round(v['total_ns']/v['calls']/1e3,3),round(v['max_ns']/1e6,3))
for k in ('parameter_installs','model_installs'):
 times=[(x['as_of_ns']-rows[0]['as_of_ns'])/1e9 for i,x in enumerate(rows) if not i or x['pipeline'][k]!=rows[i-1]['pipeline'][k]]
 print(k,len(times),times[-1],max(np.diff(times+[(rows[-1]['as_of_ns']-rows[0]['as_of_ns'])/1e9])))
print('unfinished',str(rows[-1]['pipeline']['fit_diagnostics']['fit'])[:300])

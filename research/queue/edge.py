import csv
from pathlib import Path
for h in (250,1000):
 rows=list(csv.DictReader((Path(__file__).parent/'test'/f'{h}.csv').open()))
 for s in ['0','1']:
  for k in ('qty','fresh_qty'):
   for above in (True,False):
    x=[(float(r[k]),float(r['edge'])) for r in rows if r['side']==s and r[k] and float(r[k])>0 and (float(r['hawkes_flow'])>float(r['mean_flow']))==above]
    v=sum(q for q,e in x)
    print(h,s,k,above,len(x),round(sum(q*e for q,e in x)/v,4) if v else None)

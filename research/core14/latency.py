import numpy as np,json
from pathlib import Path
from collections import defaultdict
for root in [Path('../core13'),Path('.')]:
 r=list(map(json.loads,open(root/'report')))
 first=next(i['installed_ns'] for i in r if i.get('installed'))
 values=defaultdict(list)
 raw=open(root/'data/native.tsv')
 for line in open(root/'data/stages.tsv'):
  t=int(next(raw).split()[0]);a,b,c,d,e,*_=map(int,line.split())
  values['cold' if t<first else 'warm'].append([(e-t)/1e6,(e-d)/1e6,(c-b)/1e6])
 for key,data in values.items():
  print(root,key,len(data),'total,lifecycle,apply ms',np.percentile(data,[50,95,99,100],axis=0).round(5))
 counts=[i['pipeline']['parameter_installs'] for i in r]
 starts=[i['as_of_ns'] for j,i in enumerate(r) if j and counts[j]!=counts[j-1]]
 print('sampled parameter changes vs first report s',[(x-r[0]['as_of_ns'])/1e9 for x in starts])
 print('age last s',(r[-1]['as_of_ns']-starts[-1])/1e9 if starts else None)

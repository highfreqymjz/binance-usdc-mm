import json,numpy as np,collections
r=list(map(json.loads,open('report')))
t=[x['as_of_ns'] for x in r]
s=collections.defaultdict(list)
with open('data/native.tsv') as f:
 for l in open('data/stages.tsv'):
  at=int(next(f).split()[0]);a,b,c,d,e,*_=map(int,l.split())
  j=int(np.searchsorted(t,at))-1
  if j<0 or j+1>=len(t) or r[j].get('ladder_levels')!=r[j+1].get('ladder_levels'):continue
  s[r[j].get('ladder_levels')].append([(c-b)/1e6,(e-at)/1e6,(e-a)/1e6,(d-c)/1e6,(e-d)/1e6])
for k,v in s.items():print(k,len(v),np.percentile(v,[50,99],axis=0),np.mean(v,axis=0))

from collections import Counter,defaultdict
import json
import numpy as np
data=[]
with open('data/native.tsv') as f:
 for l in open('data/stages.tsv'):
  row=list(map(int,l.split()))
  r=next(f).split('\t',3)
  data.append((int(r[0]),*row[:5],json.loads(r[3]).get('data',{}).get('e','snapshot')))
t=max(data,key=lambda r:r[5]-r[0])[0]//10**9
stats=defaultdict(list)
for l in open('cpu.jsonl'):
 a,k,n,c,w,_,main=json.loads(l)
 if main or n in ('public-cuts','trader-learning','trader-observe'):stats[n].append((a,c,w))
for sec in range(t-1,t+2):
 sel=[x for x in data if x[0]//10**9==sec]
 print(sec,len(sel),Counter(x[-1] for x in sel))
 print('ms by event',[(k,round(sum(x[5]-x[1] for x in sel if x[-1]==k)/1e6,3)) for k in set(x[-1] for x in sel)])
 print('service total,apply,lifecycle ms',*[sum(x[b]-x[a] for x in sel)/1e6 for a,b in [(1,5),(2,3),(4,5)]])
 for k,v in stats.items():
  f=np.array(v)
  i,j=np.searchsorted(f[:,0],[sec*10**9,(sec+1)*10**9])
  if i<j<len(v):print(k,'wall/cpu/wait ms',(f[j]-f[i])/1e6)
print('installs near spike')
with open('cuts.jsonl') as f:
 next(f)
 installs=0
 for line in f:
  if '"InstallModel"' in line[:240] or '"SwitchModel"' in line[:240]:
   installs+=1
   stamp=int(line.rsplit(',[',1)[1].split(',')[1])
   if abs(stamp/1e9-t)<3:print(stamp/1e9)

print("install records checked",installs)

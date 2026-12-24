import json,collections,numpy as np
rows=collections.defaultdict(list)
for line in open('cpu.jsonl'):
 t,k,name,cpu,wait,n,main=json.loads(line)
 rows['main' if main else name+k].append((t,cpu,wait,n))
for k,v in rows.items():
 a=np.array(v)
 print(k,'last counters cpu wait s',a[-1,1:3]/1e9,'sampling span',(a[-1,0]-a[0,0])/1e9,'cpu wait during sampling',(a[-1,1:3]-a[0,1:3])/1e9)
ts=np.array(rows['main'])
start=np.array([int(l.split()[0]) for l in open('data/stages.tsv')])
end=np.array([int(l.split()[4]) for l in open('data/stages.tsv')])
receipt=np.array([int(l.split()[0]) for l in open('data/native.tsv')])[:len(start)]
groups=[]
for a,b in zip(ts,ts[1:]):
 lo,hi=np.searchsorted(receipt,[a[0],b[0]])
 if lo==hi:continue
 groups.append([(b[2]-a[2])/1e6,(b[1]-a[1])/1e6,hi-lo,max(end[lo:hi]-receipt[lo:hi])/1e6])
print('corr main wait cpu frames max_delay',np.corrcoef(np.asarray(groups).T)[-1,:])
print('worst',max(groups,key=lambda r:r[-1]))

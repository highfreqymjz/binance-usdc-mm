from collections import defaultdict
import json,numpy as np,itertools
def stats(name,x):
 print(name,len(x), np.round(np.percentile(x,[50,95,99,100]),4))
a=defaultdict(list)
frames=open('data/native.tsv')
by_sec=defaultdict(list)
for stage,vis in zip(open('data/stages.tsv'),open('data/visibility.tsv'),strict=True):
 r,w,d,line=next(frames).split('\t',3)
 r,w,d=map(int,(r,w,d))
 v=int(vis.split()[0])
 start,p,ap,c,done,*_=map(int,stage.split())
 row=json.loads(line)
 if 'data' not in row:continue
 kind=row['data']['e']
 a[kind].append(((v-d)/1e6,(ap-p)/1e6,(done-r)/1e6,(done-row['data']['E']*1000000)/1e6))
 by_sec[r//1000000000].append([(v-d)/1e6,(ap-p)/1e6,(done-r)/1e6,(done-v)/1e6])
for k,rows in a.items():
 for label,col in zip(('wait','apply','total','E_to_done'),zip(*rows)):stats(k+' '+label,col)
stats('frames_per_utc_second',[len(x) for x in by_sec.values()])
for name,key in [('busy',lambda x:len(x)),('worst',lambda x:max(y[2] for y in x))]:
 sec,rows=max(by_sec.items(),key=lambda x:key(x[1]))
 print(name,sec,len(rows),'max queue,apply,total,consumer',np.max(rows,axis=0),'sum service',np.sum(rows,axis=0)[3])
reports=list(map(json.loads,open('report')))
p=reports[-1]['pipeline'];print('resync',p['last_resync_error'],'error',p['last_error'])
print('costs',[(k,v['calls'],v['max_ns']/1e6) for k,v in reports[-1]['math_cost'].items()])
print('report clock gaps',sum(bool(r.get('missing_operation_clocks')) for r in reports))

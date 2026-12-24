from score import *
def save(name,rows):
 with open(O/name,'w') as f:
  w=csv.DictWriter(f,fieldnames=rows[0]);w.writeheader();w.writerows(rows)
metrics=[];pairs=[]
for tag in ['front','display','inclusive']:
 arrays=defaultdict(list)
 for k in range(8,13):
  with np.load(O/f'{tag}{k}.npz') as d:
   for key in d.files: arrays[key].append(d[key])
   arrays['run'].append(np.full(len(d['time']),k))
   arrays['sec'].append((d['time']-d['time'][0])//10**9)
 a={k:np.concatenate(v) for k,v in arrays.items()}
 y=a['actual'];w=a['width'];run=a['run'];N=len(y)
 def gross(x):return w*x[:,:2].sum(1)+x[:,2]-x[:,3]
 def loss(x):
  e=(x-y)**2
  return np.stack([e[:,2:4].mean(1),e[:,:2].mean(1),(gross(x)-gross(y))**2,e[:,6]],1)
 models=[s for s in a if a[s].ndim==2]
 losses={s:loss(a[s]) for s in models}
 groups={'all':run>0,**{str(k):run==k for k in range(8,13)},'open':a['kind']==0,'ticker':a['kind']==1,'trade':a['kind']==2,'late':a['late'],'live':~a['late'],'H0':a['mask']==0,'H+':a['mask']>0,'after8':run>8}
 for g,v in groups.items():
  for s in models:
   x=a[s];j=losses[s][v].mean(0)
   metrics.append(dict(tag=tag,group=g,model=s,n=v.sum(),late=a['late'][v].sum(),mb=x[v,0].mean(),ma=x[v,1].mean(),jb=x[v,2].mean(),ja=x[v,3].mean(),gross=gross(x)[v].mean(),J=j[0],F=j[1],G=j[2],cross=j[3]))
  for pair in 'J0:J1 J0:RA J0:RT J1:RA J1:RT J0:RAHK J0:RAH J1:R F:R FA:RA FAH:RAH FAHK:RAHK R:RA R:RH R:RK RA:RAH RA:RAK RAH:RAHK RAK:RAHK RHK:RAHK RAH:RAHM RAHM:RAHMK RAHK:RAHKP R:RT RT:RTA RTA:RTAH RTAH:RTAHK RA:RAHK R:RAHK'.split():
   b,m=pair.split(':')
   if b not in losses:continue
   base=losses[b][v];delta=base-losses[m][v];avg=delta.mean(0);pct=avg/base.mean(0)*100
   d=dict(tag=tag,group=g,pair=pair,n=len(base))
   for l,key in enumerate('JFGC'):
    d[key]=pct[l];d[key+'diff']=avg[l]
   for secs in [30,60,120]:
    block=run[v]*100000+a['sec'][v]//secs
    for l,key in enumerate('JFG'):
     z=np.bincount(block,weights=delta[:,l]-avg[l])
     num=len(np.unique(block));se=np.linalg.norm(z)*np.sqrt(num/(num-1))/len(base)
     d[key+str(secs)]=1.96*se/base[:,l].mean()*100
   d['wins']=sum((losses[b][v&(run==r),0]-losses[m][v&(run==r),0]).sum()>0 for r in range(8,13))
   pairs.append(d)
save('metrics.csv',metrics);save('pairs.csv',pairs)

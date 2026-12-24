from build import *
from collections import defaultdict
W=csv.writer(open('closed_exit.csv','w'));W.writerow('run sweep rule d wait exitDist kind origin side entryTime entryPrice lots closed left held area gross'.split())
for r in runs:
 a=np.load(r+'-long.npz');Z=a['sealed'];x=a['plans'];L=a['legs'];t=x[:,0];tr=a['tr'];start=a['bt'][0]+1000
 z=np.load(r+'-fills.npz');rows=z['rows'];life=z['life'];end,M=z['terminal']
 i,s,d,h,T,p,F,G,B=rows.T
 for sw,n in enumerate([F,G]):
  paths=defaultdict(list);series=defaultdict(list)
  for o,side,dist,trade,at,px,f in rows[(n>0)&(T<=life[i,0])&(x[i,1]>=start)][:,[0,1,2,3,4,5,6+sw]].tolist():
   key=o,side,dist
   if not paths[key]:series[side,dist].append(o)
   paths[key].append((at,f,px,trade))
  for depth in [3,5,10,20]:
   u=ds.index(depth);eligible=[]
   for side in [0,1]:
    for o in series[side,u]:
     sign=1-2*side;age,span,old,new,service=Z[o,side,u]
     if age>1000 or span<1000 or service<=0:continue
     if sign*x[o,4]<=-5 and sign*x[o,5]>=0:
      eligible.append((o,side,'plus' if new+service>old else 'other'))
   for wait in [0,1000,5000]:
    for out in [0,3,10,20]:
     lock=defaultdict(lambda:-1)
     for o,side,rule in sorted(eligible):
      e=paths[o,side,u];t0=e[0][0];p0=e[0][2];qty0=sum(v for _,v,_,_ in e)
      q=0;cash=0;last=t0;area=0;sign=1-2*side
      for tt,v,px,j0 in e:
       area+=q*q*(tt-last);last=tt;q+=v;cash-=sign*v*px
      begin=max(o+1,np.searchsorted(t,last+wait))
      vout=ds.index(out);ids=series[1-side,vout];stop=len(t)
      for j in range(br(ids,begin-1),len(ids)):
       k=ids[j]
       for tt,v,px,trade in paths[k,1-side,vout]:
        assert tt>=last
        f=min(q,v);area+=q*q*(tt-last);last=tt;q-=f;cash+=sign*f*px
        if not q:stop=k;break
       if not q:break
      area+=q*q*(end-last);gross=cash+sign*q*M
      vals=[o,side,t0,p0,qty0,qty0-q,q,((end if q else last)-t0)/1000,area/1000,gross]
      for kind in ['matched','serial']:
       if kind=='serial':
        if o<=lock[rule]:continue
        lock[rule]=stop
       W.writerow([r,sw,rule,depth,wait,out,kind,*vals])
 print(r,flush=True)

import csv,numpy as np
NAMES='side trigger spread imbalance depth age service momentum flow joint change global'.split()
def writer(name,h):
 f=open(name+'.csv','w');files.append(f);w=csv.writer(f);w.writerow(('depth run H cost model '+h).split());return w
files=[]
def pref(group,t,m,y,valid):
 ix=np.flatnonzero(valid);ix=ix[np.argsort(m[ix])]
 def sums(i,j):
  u=np.searchsorted(m[i],t[j],side='left')
  assert np.all((u==0)|(m[i[np.maximum(0,u-1)]]<t[j])) if len(i) else np.all(u==0)
  L=np.searchsorted(m[i],t[j]-window) if window else 0
  C=np.vstack([np.zeros(y.shape[1]),y[i].cumsum(0)])
  return (u-L)[:,None],C[u]-C[L]
 n,v=sums(ix,slice(None));g=v/np.maximum(n,1)
 yield 'global',g
 for name,x in zip(NAMES,group.T):
  z=np.zeros_like(g)
  for b in np.unique(x):
   j=np.flatnonzero(x==b);u,w=sums(ix[x[ix]==b],j);a=np.sqrt(n[j])
   z[j]=(w+g[j]*a)/np.maximum(1,u+a)
  yield name,z
import sys,csv,json,math
from pathlib import Path
from bisect import bisect_right as br,bisect_left as bl
from itertools import islice
from decimal import Decimal
from functools import lru_cache
import numpy as np
P=Path(__file__).resolve().parent
MS=10**6; INF=2**62
def run(k):
 root=P.parent/f'core{k}'
 X=np.loadtxt(P.parent/f'penetration_study/input{k}',dtype=np.int64)
 a=np.load(P.parent/f'causal_joint/c{k}.npz')['a']
 probes=[tuple(map(int,l.split())) for l in open(root/'clock.tsv') if len(l.split())==3]
 bt=[];bn=[];B=[];D=[];tr=[];ts=[];tn=[];moves=[];change=[];own=[[],[]];seen=[];cuts=[]
 ix=0;upper=INF;dw=-INF;prev=0
 with open(root/'wire10.tsv') as w,open(root/'data10/stages.tsv') as ss,open(root/'data10/visibility.tsv') as vs:
  for line,stage,vis in zip(w,islice(ss,2,None),islice(vs,2,None),strict=True):
   now=int(stage.split()[4]);assert now>prev;prev=now
   _,visible,wall,*_=map(int,vis.split());dw=max(dw,wall-visible)
   while ix<len(probes) and probes[ix][2]<=now+wall-visible:
    l,m,r=probes[ix];upper=min(upper,(m+1)*MS-l);ix+=1
   _,_,t,kind,b,h,db,dh,m,p,q,nq=line.split();t=int(t)
   if kind not in ['bookTicker','aggTrade']:continue
   seen.append(now);cuts.append((now+upper+dw)//MS)
   if kind=='bookTicker':
    price=(int(Decimal(b)*100),int(Decimal(h)*100))
    for s in [0,1]:
     if not B or price[s]!=B[-1][s]:own[s].append(len(B))
    if B and price!=B[-1]:
     moves.append(len(B));change.append(t)
    bt.append(t);bn.append(now);B.append(price);D.append((int(Decimal(db)*1000),int(Decimal(dh)*1000)))
   else:
    ts.append(t);tn.append(now);tr.append((1-int(m),int(Decimal(p)*100),int(Decimal(nq)*1000)))
 assert sorted(bt)==bt and sorted(ts)==ts
 limit=min(bt[-1],ts[-1])-1
 def seal(t):return max(bn[br(bt,t)],tn[br(ts,t)]) if t<=limit else INF
 def mid(t):return sum(B[br(bt,t)-1])/2
 @lru_cache(None)
 def order(s,now,both=False):
  i=br(bn,now)-1; p=B[i][s];ids=moves if both else own[s];j=br(ids,i)
  stop=bt[ids[j]] if j<len(ids) else INF
  cut=max(bt[i],cuts[br(seen,now)-1])
  return i,p,cut,stop
 @lru_cache(None)
 def events(s,now,both=False):
  i,p,c,stop=order(s,now,both);out=[]
  if c<min(stop,limit+1):
   at=br(bt,c)-1
   d=D[i][s] if tag=="v" else max(D[u][s] for u in range(max(i,bl(bt,c)-1),at+1))
   for j in range(br(ts,c),bl(ts,min(stop,limit+1))):
    side,px,n=tr[j]
    if side==s and px==p and tn[j]>now:
     if n>d:out.append((ts[j],j,n-d,p,s))
     d=max(0,d-n)
  return out
 def take(ev,r,lo=-1,hi=INF):
  for t,j,n,p,s in ev:
   if t<=lo:continue
   if t>hi or not r:break
   f=min(r,n);r-=f;yield t,j,f,p,s
 def ledger(e,end):
  q=cash=nom=area=qty=held=peak=0;last=0;used=set();dur=[];start=None
  for t,j,n,p,s in sorted(e):
   assert j not in used and last<=t<=end and n<=tr[j][2];used.add(j)
   area+=q*q*(t-last);held+=(q!=0)*(t-last);last=t
   v=(1-2*s)*n;cash-=v*p;nom+=n*p;qty+=n
   if not q or q*(q+v)<0:
    if q:dur.append(t-start)
    start=t
   q+=v;peak=max(peak,abs(q))
   if not q:dur.append(t-start)
  area+=q*q*(end-last);held+=(q!=0)*(end-last)
  mark=q*mid(end)
  return [cash,mark,cash+mark,nom,qty,q,area/1000,held/1000,peak,len(dur),sum(dur)/1000]
 O=[tuple(map(int,row)) for row in np.loadtxt(P.parent/f'cycle_study/origins{k}',dtype=np.int64)]
 z=np.load(f'{tag}{k}.npz');X=z['x'];t=z['time'][:,0];m=z['time'][:,1];rev=z['ids'][:,2].astype(bool)
 y=z['y'][:,0];d=z['dual'][:,0]
 def val(v):return np.stack([v[...,0],v[...,0]-v[...,1]*.00005-v[...,2]*.005],-1)
 r=val(y[:,2:])-val(y[:,1:2]);global window
 for window in [None,120*10**9]:
  models=zip(pref(X,t,m,val(y[:,0]),np.ones_like(rev)),pref(X,t,m,r.reshape(len(t),4),rev),pref(X[::2],t[::2],m[::2],val(d),np.ones_like(rev[::2])))
  for (name,p),(_,b),(_,l) in models:
   if name not in ('global','joint','momentum','service','age'):continue
   for cap in [14,28]:
    for j in [0,1]:
     for rule in (['fixed','adapt'] if name=='global' and not window else ['adapt']):
      e=[];q=u=steps=add=K=C=R=0
      for i,(_,now,mat,stop,_,spell,kind) in enumerate(O):
       if now<=u:continue
       vals=[p[2*i,j],p[2*i+1,j],l[i,j]]
       if q:
        sides=[int(q>0)]
        if abs(q)+14<=cap and (rule=='fixed' or vals[2]>vals[sides[0]]+1e-10):
         sides=[0,1];add+=1
       else:
        if rule=='adapt' and max(vals)<=1e-10:continue
        pick=2 if rule=='fixed' else vals.index(max(vals))
        sides=[0,1] if pick==2 else [pick]
       steps+=1;u=mat
       for s in sides:
        f=list(take(events(s,now,True),14))
        if len(sides)==1 and not q and i+1<len(O) and rev[2*i+2]:
         v=O[i+1][1];cut=order(s,v)[2]
         keep,rep=b[2*i+2+s,j],b[2*i+2+s,j+2]
         if keep>=max(0,rep)-1e-10:K+=1
         else:
          f=[a0 for a0 in f if a0[0]<=cut]
          if rep>1e-10:
           R+=1;f+=list(take(events(s,v,True),14-sum(vv[2] for vv in f)))
          else:C+=1
        e+=f;q+=(1-2*s)*sum(vv[2] for vv in f)
       assert abs(q)<=cap
      cash,mark,g,nom,qty,left,A,held,peak,closed,_=ledger(e,limit)
      assert q==left and peak<=cap
      ww.writerow([tag,k,window or 0,name,cap,j,rule,steps,add,K,C,R,qty,left,A,held,peak,closed,cash,mark,g,nom,g-j*(nom*.00005+A*.005)])
ww=csv.writer(open('carry.csv','w'));ww.writerow('tag run window model cap cost rule steps add keep cancel replace lots left area held peak closed cash mark gross turnover net'.split())
for tag in 'mv':
 for k in range(8,13):run(k);print(tag,k,flush=True)

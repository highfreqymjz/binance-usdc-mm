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
 @lru_cache(None)
 def exitpath(s,u,r):
  z=[]
  while r and u<INF:
   w=list(take(events(s,u),r));z+=w;r-=sum(x[2] for x in w)
   v=seal(order(s,u)[3]);assert v>u;u=v
  return z,u
 def path(e,mat):
  q=sum((1-2*x[-1])*x[2] for x in e)
  z,u=exitpath(int(q>0),mat,abs(q))
  return e+z,u
 def metrics(e,end):
  if not e:return [0]*7
  cash,m,g,n,f,q,A,*_=ledger([v for v in e if v[0]<=end],end)
  return [g,n,A,f,q,cash,m]
 def feature(s,i,now,kind,spell,idx):
  d,h=D[i][s],D[i][1-s];b,l=B[i];sign=1-2*s
  age=(now-bn[spell])/MS;mask=int(a[idx,5])
  flow=sum((2*tr[j][0]-1)*tr[j][2] for j in range(bl(tn,now-10**9),br(tn,now)))
  mom=sign*(b+l-sum(B[max(0,br(bn,now-10**9)-1)]))
  imb=int(d>2*h)-int(h>2*d);dep=int(d>28)+int(d>280)+int(d>1400)
  return [s,kind,int(l-b>1),imb,dep,int(age>=100)+int(age>=500),((mask>>s)&1)+2*((mask>>(1-s))&1),int(mom>0)-int(mom<0),sign*((flow>0)-(flow<0)),(imb+1)*12+3*dep+kind]
 data=[];tim=[];ft=[];ids=[];acct=[];fixed=[];dual=[]
 H=[60000,180000]
 for n,(idx,now,mat,t,_,spell,kind) in enumerate(O):
  i=br(bn,now)-1;c=order(0,now)[2]
  assert mat==seal(t) and t==order(0,now,True)[3]
  legs=[list(take(events(s,now,True),14)) for s in range(2)]
  e,u=path(legs[0]+legs[1],mat);fixed.append([u,*metrics(e,limit)])
  dual.append([metrics(e,min(limit,max(t,c)+h)) for h in H])
  for s in range(2):
   new=legs[s];z,u=path(new,mat)
   choices=[(z,u)]
   rev=n>0 and O[n-1][5]==spell
   if rev:
    old=list(take(events(s,O[n-1][1],True),14))
    pre=[x for x in old if x[0]<=c]
    assert all(x[0]>c for x in new)
    rep=pre+list(take(new,14-sum(v[2] for v in pre)))
    if tag=='f':
     # old leg gets at least the cumulative fills of a fresh order
     merged={};levels=[0,0];out=[]
     for j,leg in enumerate([old,rep]):
      for tt,id0,f,px,side in leg:merged.setdefault((tt,id0,px,side),[0,0])[j]=f
     for (tt,id0,px,side),increments in sorted(merged.items()):
      prev=max(levels);levels=[a0+b0 for a0,b0 in zip(levels,increments)]
      if max(levels)>prev:out.append((tt,id0,max(levels)-prev,px,side))
     old=out
    choices.extend(path(x,mat) for x in [pre,old,rep])
   else:choices+=[([],mat)]*3
   ends=[max(t,c)+h for h in H]
   data.append([[metrics(e,min(end,limit)) for e,_ in choices] for end in ends])
   acct.append([[v,*metrics(e,limit)] for e,v in choices])
   tim.append([now,*[seal(end) for end in ends]])
   prev=D[br(bn,O[n-1][1])-1][s] if rev else D[i][s]
   ft.append(feature(s,i,now,kind,spell,idx)+[int(D[i][s]>prev)-int(D[i][s]<prev)]);ids.append([n,spell,rev,idx])
 np.savez_compressed(P/f'{tag}{k}',dual=dual,time=np.array(tim,dtype='i8'),x=ft,ids=ids,y=data,acct=np.array(acct,dtype=object)[:,:,1:].astype(float),close=np.array(acct,dtype=object)[:,:,0].astype('i8'),fixed=np.array(fixed,dtype=object)[:,1:].astype(float),fc=np.array(fixed,dtype=object)[:,0].astype('i8'))
 print(tag,k,len(O),flush=True)
visible=sys.argv[2]=='v';tag=sys.argv[2]
run(int(sys.argv[1]))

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
 z=np.load((P if k>12 else P.parent/"causal_joint")/f"c{k}.npz");a=z["a"]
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
 O=[(j,int(t),int(u),int(a[j,4]),int(a[j,-1])) for j,(t,u) in enumerate(z["times"]) if k!=8 or t>=z["times"][0,0]+300*10**9]
 first=int(z['times'][np.flatnonzero(a[:,6]==0)[0],1])
 O=[r for r in O if r[1]>first]
 if k<=12:assert np.array_equal([r[1] for r in O],np.loadtxt(P.parent/f'cycle_study/origins{k}',dtype='i8')[:,1])
 @lru_cache(None)
 def exitpath(s,u,r):
  z=[]
  while r and u<INF:
   w=list(take(events(s,u),r));z+=w;r-=sum(x[2] for x in w)
   v=seal(order(s,u)[3]);assert v>u;u=v
  return z,u
 @lru_cache(None)
 def tail(q,mat,end):
  if not q:return (0,0,0.)
  r=q;last=end-60000;cash=nom=A=0
  for t,j,f,p,s in exitpath(int(q>0),mat,abs(q))[0]:
   if t>end:break
   assert t>=last
   A+=r*r*(t-last);last=t;v=f*(1-2*s);r+=v;cash-=p*v;nom+=f*p
  return cash+r*mid(end),nom,(A+r*r*(end-last))/1000
 grid=range(-28,29,14)
 def value(e,q,mat,end):
  r=q;cash=nom=A=0
  for t,j,f,p,s in sorted(e):
   v=f*(1-2*s);cash-=v*p;nom+=f*p
   A+=((r+v)**2-r*r)*(end-60000-t);r+=v
  m,n,h=tail(r,mat,end)
  return (cash+m,nom+n,A/1000+h)
 rows=[];fills=[];labels=[];which=[];diag=[]
 for n,(idx,now,mat,t,spell) in enumerate(O):
  i,p,c,stop=order(0,now,True);assert t==stop and mat==seal(t)
  end=max(t,c)+60000;rev=n>0 and spell==O[n-1][-1]
  raw=[events(s,now,True) for s in range(2)]
  b,h=D[i];flow=sum((2*tr[j][0]-1)*tr[j][2] for j in range(bl(tn,now-10**9),br(tn,now)))
  grp=(1+int(b>2*h)-int(h>2*b))*3+1+(flow>0)-(flow<0)
  rows.append([now,mat,seal(end),spell,grp,rev,t,c])
  legs=[list(take(raw[s],r)) for r in (14,28) for s in (0,1)]
  acts=legs+[legs[0]+legs[1],legs[2]+legs[3]]
  for s in (0,1):
   old=list(take(events(s,O[n-1][1],True),14)) if rev else []
   pre=[x for x in old if x[0]<=c];rep=pre+list(take(raw[s],14-sum(x[2] for x in pre)))
   acts.extend([pre,old,rep] if rev else [[],[],[]])
   f=sum(x[2] for x in legs[s]);diag.append([n,s,f,f*(1-2*s)*(mid(t)-sum(B[i])/2)])
  for j,e in enumerate(acts):
   for v in e:fills.append((n,j,*v))
  if not any(acts) or end>limit:continue
  cache={}
  def scores(e):
   key=tuple(e)
   if key not in cache:cache[key]=np.array([value(e,q,mat,end) for q in grid])
   return cache[key]
  labels.append([scores(acts[j])-scores([] if j<6 else acts[6 if j<9 else 9]) for j in [0,1,2,3,4,5,7,8,10,11]])
  which.append(n)
 np.savez_compressed(P/f'{tag}{k}',rows=np.array(rows,'i8'),fills=fills,y=labels,ix=which,diag=diag,end=[limit,mid(limit)])
 print(tag,k,len(rows),len(which),flush=True)
tag=sys.argv[2];run(int(sys.argv[1]))

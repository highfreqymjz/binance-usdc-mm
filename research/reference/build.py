import sys, csv, json, math
from pathlib import Path
from bisect import bisect_right as br,bisect_left as bl
from itertools import islice
from decimal import Decimal
from functools import lru_cache
import numpy as np
P=Path(__file__).resolve().parent
MS=10**6;INF=2**62
def run(k):
 root=P.parent/{0:'seven',1:'second',2:'native'}.get(k,f'core{k}')
 probes=[tuple(map(int,l.split())) for l in open(root/'clock.tsv') if len(l.split())==3]
 bt=[];bn=[];B=[];D=[];tr=[];ts=[];tn=[];moves=[];own=[[],[]];seen=[];cuts=[];O=[]
 ix=0;upper=INF;lower=-INF;prev=0;last=0;price=None;ref=None
 with open(root/'wire10.tsv') as w,open(root/'data10/stages.tsv') as ss,open(root/'data10/visibility.tsv') as vs,open(root/'stream.jsonl','rb') as rs:
  for line,stage,vis,raw in zip(w,islice(ss,2,None),islice(vs,2,None),rs,strict=True):
   now=int(stage.split()[4]);assert now>prev;prev=now
   _,visible,wall,*_=map(int,vis.split());clock=now+wall-visible
   while ix<len(probes) and probes[ix][2]<=clock:
    l,m,r=probes[ix];upper=min(upper,(m+1)*MS-l);lower=max(lower,m*MS-r);ix+=1
   _,_,t,kind,b,h,db,dh,m,p,q,nq=line.split();t=int(t);fire=False
   if kind=='markPriceUpdate':
    o=json.loads(raw)['data'];assert o['e']==kind and o['s']=='ETHUSDC'
    ref=(float(o['i'])*100,float(o['p'])*100,now)
   if kind not in ['bookTicker','aggTrade']:continue
   seen.append(now);cuts.append((clock+upper)//MS)
   if kind=='bookTicker':
    price=(int(Decimal(b)*100),int(Decimal(h)*100))
    for s in [0,1]:
     if not B or price[s]!=B[-1][s]:own[s].append(len(B))
    if not B or price!=B[-1]:
     if B:moves.append(len(B))
     fire=True;begin=t;last=now
    elif now-last>=100*MS:fire=True;last=now
    bt.append(t);bn.append(now);B.append(price);D.append((int(Decimal(db)*1000),int(Decimal(dh)*1000)))
   else:
    ts.append(t);tn.append(now);tr.append((1-int(m),int(Decimal(p)*100),int(Decimal(nq)*1000)))
    s,px,n=tr[-1];fire=price and t>begin and px==price[s] and n>0
   if fire and ix and ref:
    O.append((now,(clock+lower)//MS,cuts[-1],sum(price)/2,*ref[:2],(now-ref[2])/MS,(upper-lower)/MS))
 assert sorted(bt)==bt and sorted(ts)==ts and lower<=upper
 limit=min(bt[-1],ts[-1])-1
 def seal(t):return max(bn[br(bt,t)],tn[br(ts,t)]) if t<=limit else INF
 def mid(t):return sum(B[br(bt,t)-1])/2
 @lru_cache(None)
 def order(s,now,both=False):
  i=br(bn,now)-1; p=B[i][s];ids=moves if both else own[s];j=br(ids,i)
  stop=bt[ids[j]] if j<len(ids) else INF
  cut=max(bt[i],cuts[br(seen,now)-1]+delay)
  return i,p,cut,stop
 @lru_cache(None)
 def events(s,now,both=False):
  i,p,c,stop=order(s,now,both);out=[]
  if c<min(stop,limit+1):
   at=br(bt,c)-1
   d=max(D[u][s] for u in range(max(i,bl(bt,c)-1),at+1))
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
 def exitpath(s,u,r):
  z=[]
  while r and u<INF:
   w=list(take(events(s,u),r));z+=w;r-=sum(x[2] for x in w)
   v=seal(order(s,u)[3]);assert v>u;u=v
  return z,u
 X=np.asarray(O);clock=X[:,1];M=X[:,3]
 def ema(x):
  a=x.copy()
  for j in range(1,len(a)):
   a[j]=x[j]+math.exp((O[j-1][0]-O[j][0])/30e9)*(a[j-1]-x[j])
  return a
 idx=np.searchsorted(X[:,0],X[:,0]-1e9,side='right')-1;idx=np.maximum(0,idx)
 S={'local':ema(M)-M,'moment':M-M[idx]}
 for j,name in [(4,'index'),(5,'mark')]:
  gap=X[:,j]-M;S[name]=gap-ema(gap)
  S[name][X[:,6]>2000]=np.nan
 if k<=9:
  tapes=[np.load(n+'.npy',mmap_mode='r') for n in ['futures-ETHUSDT','spot-ETHUSDT','spot-USDCUSDT']]
  for lag in [25,100,250]:
   vals=[]
   for tape in tapes:
    j=np.searchsorted(tape[:,0],clock-lag,side='left')-1;assert j.min()>=0 and np.all(tape[j,0]<clock-lag)
    vals.append(tape[j,1])
   for name,u in zip(['perp','spot'],vals[:2]):
    v=100*u/vals[2];gap=v-M;S[name+str(lag)]=gap-ema(gap)
    S[name+'Move'+str(lag)]=v-v[idx]
 for delay in [5,20]:
  order.cache_clear();events.cache_clear()
  out=[];T=[];post=[]
  for j,(now,*_) in enumerate(O):
   if now-O[0][0]<30e9:continue
   i,p,c,stop=order(0,now,True);mat=seal(stop)
   if mat==INF or c>limit:continue
   mark=mid(c);z=[mid(c+h)-mark if c+h<=limit else np.nan for h in (250,1000)]
   T.append([j,now,mat,c,stop])
   for s in (0,1):
    e=list(take(events(s,now,True),14));n=sum(v[2] for v in e);sig=1-2*s
    post.append(sum(f*sig*(mid(tt+1000)-p) for tt,_,f,p,_ in e) if all(tt+1000<=limit for tt,_,_,_,_ in e) else np.nan)
    r,u=exitpath(1-s,mat,n);allfills=e+r
    end=max(stop,c)+60000
    res=ledger(allfills,limit);short=ledger([v for v in allfills if v[0]<=end],end) if end<=limit else [np.nan]*11
    out.append([*z,n,n*sig*(mid(stop)-B[i][s]),short[2],short[3],short[6],*res[:7],u])
  a=np.array(T,dtype='i8')
  np.savez_compressed(f'r{k}_{delay}',post=np.array(post).reshape(-1,2),X=X[a[:,0]],T=a,names=list(S),scores=np.column_stack(list(S.values()))[a[:,0]],Y=np.array(out,dtype=object)[:,:-1].astype(float).reshape(-1,2,14),close=np.array(out,dtype=object)[:,-1].astype('i8').reshape(-1,2))
  print(k,delay,len(T),upper-lower,flush=True)
for k in map(int,sys.argv[1:]):run(k)

"""Read a complete public capture in process receive order, reject discontinuities."""
from pathlib import Path
import json,sys,math
from bisect import bisect_right as br,bisect_left as bl
from functools import lru_cache
from decimal import Decimal
import numpy as np
INF=2**62
def run(src,dst):
 bt=[];bn=[];B=[];D=[];tr=[];ts=[];tn=[];moves=[];own=[[],[]];seen=[];cuts=[];O=[]
 prev=-1;lo=-INF;hi=INF;prices={};seq={};last=0;mark=None;done=False;anchor=None;ag=None
 for line,raw in enumerate(open(src)):
  n,kind,t,w,x=json.loads(raw);assert n==line and t>=prev and not done
  prev=t;now=t*1000 if not seen else max(t*1000,seen[-1]+1)
  if anchor is None:anchor=w-t/1000
  if abs(w-t/1000-anchor)>5:raise ValueError('clock discontinuity')
  if kind=='end':done=x=='complete';break
  if kind=='clock':
   start,wall,m=x
   lo=max(lo,m*1000-t);hi=min(hi,(m+1)*1000-start);assert hi>=lo
   continue
  assert hi<INF
  d=x['data'];sym=d['s'];fire=False
  if kind in ('spot','book'):
   key=kind,sym;assert d['u']>seq.get(key,-1);seq[key]=d['u']
   b,a=float(d['b']),float(d['a']);assert 0<b<a
   prices[key]=((a+b)*.5,t)
   if key!=('book','ETHUSDC'):continue
   price=tuple(int(Decimal(d[h])*100) for h in ('b','a'))
   for s in (0,1):
    if not B or price[s]!=B[-1][s]:own[s].append(len(B))
   if not B or price!=B[-1]:
    if B:moves.append(len(B))
    fire=True;begin=d['T'];last=t
   elif t-last>=100000:fire=True;last=t
   bt.append(d['T']);bn.append(now);B.append(price);D.append(tuple(int(Decimal(d[h])*1000) for h in ('B','A')))
  elif kind=='trades' and d['e']=='aggTrade':
   assert sym=='ETHUSDC' and (ag is None or d['a']==ag+1);ag=d['a']
   s=1-int(d['m']);p=int(Decimal(d['p'])*100);q=int(Decimal(d['nq'])*1000)
   ts.append(d['T']);tn.append(now);tr.append((s,p,q));fire=B and d['T']>begin and p==B[-1][s] and q>0
  elif kind=='trades' and d['e']=='markPriceUpdate':mark=float(d['i'])*100,float(d['p'])*100,t;continue
  else:raise ValueError(kind)
  if seen and now<=seen[-1]:raise ValueError('ambiguous monotonic order')
  seen.append(now);cuts.append((t+hi)//1000)
  keys=[('book','ETHUSDT'),('spot','ETHUSDT'),('spot','USDCUSDT')]
  if fire and mark and all(h in prices for h in keys):
   (perp,tp),(spot,ts0),(fx,tf)=map(prices.get,keys)
   O.append((now,(t+lo)//1000,cuts[-1],sum(B[-1])/2,*mark[:2],(t-mark[2])/1000,100*perp/fx,100*spot/fx,(t-min(tp,ts0,tf))/1000))
 assert done and len(O)>1 and O[-1][0]-O[0][0]>95e9
 assert sorted(bt)==bt and sorted(ts)==ts and lo<=hi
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
 for name,u in zip(['perp','spot'],X[:,7:9].T):
  gap=u-M;S[name]=gap-ema(gap);S[name+'Move']=u-u[idx]
  S[name][X[:,9]>2000]=np.nan;S[name+'Move'][(X[:,9]>2000)|(X[idx,9]>2000)]=np.nan
 for delay in [5,20]:
  order.cache_clear();events.cache_clear()
  out=[];T=[]
  for j,(now,*_) in enumerate(O):
   if now-O[0][0]<30e9:continue
   i,p,c,stop=order(0,now,True);mat=seal(stop)
   if mat==INF or c>limit:continue
   mark=mid(c);z=[mid(c+h)-mark if c+h<=limit else np.nan for h in (250,1000)]
   T.append([j,now,mat,c,stop])
   for s in (0,1):
    e=list(take(events(s,now,True),14));n=sum(v[2] for v in e);sig=1-2*s
    r,u=exitpath(1-s,mat,n);allfills=e+r
    end=max(stop,c)+60000
    res=ledger(allfills,limit);short=ledger([v for v in allfills if v[0]<=end],end) if end<=limit else [np.nan]*11
    out.append([*z,n,n*sig*(mid(stop)-B[i][s]),short[2],short[3],short[6],*res[:7],u])
  a=np.array(T,dtype='i8')
  np.savez_compressed(dst+f"_{delay}",X=X[a[:,0]],T=a,names=list(S),scores=np.column_stack(list(S.values()))[a[:,0]],Y=np.array(out,dtype=object)[:,:-1].astype(float).reshape(-1,2,14),close=np.array(out,dtype=object)[:,-1].astype('i8').reshape(-1,2))
  print(dst,delay,len(T),hi-lo,flush=True)
if __name__=='__main__':run(*sys.argv[1:])

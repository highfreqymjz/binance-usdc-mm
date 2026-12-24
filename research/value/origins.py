from pathlib import Path
import sys,json
from itertools import islice
from bisect import bisect_right as br,bisect_left as bl
from collections import Counter
from decimal import Decimal
import numpy as np
O=Path(__file__).resolve().parent; R=O.parent
sys.path.insert(0,str(R/'binance-usdc-mm'))
from verification.joint_price import states
from verification.study_comparison import packets
MS=10**6
def run(k):
 root=R/f'core{k}'
 with open(root/'report10') as f: first=next(x for x in map(json.loads,f) if x.get('installed') and x.get('beta_per_second'))
 beta=np.array(first['beta_per_second']);ready=max(first['as_of_ns'],first['installed_ns'])
 probes=[tuple(map(int,l.split())) for l in open(root/'clock.tsv') if len(l.split())==3]
 assert all(a[2]<=b[2] for a,b in zip(probes,probes[1:]))
 with open(root/'wire10.tsv') as f,open(root/'data10/visibility.tsv') as v:
  events=list(packets(f,v))
 ix=0;upper=10**30;dw=-10**30;prev=0;price=None; mask=0;last=0
 B=[];T=[];orig=[];n=0
 with open(root/'wire10.tsv') as f,open(root/'data10/stages.tsv') as s,open(root/'data10/visibility.tsv') as v:
  for i,(wire,st,vs) in enumerate(zip(f,islice(s,2,None),islice(v,2,None),strict=True)):
   now=int(st.split()[4]);assert now>prev;prev=now
   events[i]=(now,*events[i][1:])
   read,visible,wall,*_=map(int,vs.split());dw=max(dw,wall-visible)
   while ix<len(probes) and probes[ix][2]<=now+wall-visible:
    l,m,r=probes[ix];upper=min(upper,(m+1)*MS-l);ix+=1
   _,_,tx,kind,b,a,Bd,Ad,m,p,q,nq=wire.split();tx=int(tx);flag=-1
   if kind=='bookTicker':
    pp=(int(Decimal(b)*100),int(Decimal(a)*100));depth=(int(Decimal(Bd)*1000),int(Decimal(Ad)*1000))
    if pp!=price:
     if price is not None:flag=0
     price=pp;begin=tx;mask=0;last=now;bid=len(B)
    elif now-last>=100*MS:flag=1;last=now
    B.append((tx,now,price))
   elif kind=='aggTrade':
    side=1-int(m);px=int(Decimal(p)*100);v=int(Decimal(nq)*1000)
    assert 0<=v<=Decimal(q)*1000
    T.append((tx,now,side,px,v))
    if price and tx>begin and price[side]==px and v:
     mask|=1<<side;flag=2
   if flag>=0 and now>ready and ix and bid>0:
    cut=max(begin,(now+upper+dw)//MS)
    orig.append((now,cut,begin,bid,mask,flag,depth))
 bt=[x[0] for x in B];ts=[x[0] for x in T]
 assert bt==sorted(bt) and ts==sorted(ts)
 ends=[i for i in range(1,len(B)) if B[i][2]!=B[i-1][2]]
 diag=Counter();data=[];count=Counter()
 stream=states(events,(x[0] for x in orig),beta,diag)
 for (now,cut,begin,bid,h,flag,depth),(model,_,z) in zip(orig,stream,strict=True):
  pos=br(ends,bid)
  if pos>=len(ends):count['end']+=1;continue
  end=ends[pos];stop=B[end][0];p=B[bid][2];u=br(ts,stop);v=br(bt,stop)
  if u==len(ts) or v==len(bt):count['censor']+=1;continue
  if model is None:count['missing']+=1;continue
  mat=max(T[u][1],B[v][1]);assert mat>now
  y=(sum(B[v-1][2])-sum(p))/2
  def vol(start,limit):
   x=[0,0]
   for t,done,s,px,n in T[br(ts,start):limit]:
    if p[s]==px and (start<cut or done>now):x[s]+=n
   return x
  full=vol(begin,bl(ts,stop));rem=vol(cut,bl(ts,stop));tie=vol(cut,u)
  mu,A,_=model;ex=A@z;r=mu+ex
  data.append([now,mat,begin,cut,stop,h,flag,y,(p[1]-p[0])/2,*full,*rem,*tie,*depth,*r[4:8],*ex[4:8],*mu[4:8],bid])
 np.savez_compressed(O/f'c{k}',a=np.array(data,float),times=np.array([x[:2] for x in data],np.int64),beta=beta)
 print(k,len(orig),len(data),count,diag,beta,flush=True)
if __name__=='__main__':run(int(sys.argv[1]))

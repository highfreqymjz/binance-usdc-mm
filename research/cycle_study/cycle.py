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
 def gen(s,now):
  # current visible book only. Future service is a label.
  i=br(bn,now)-1;p=B[i][s];j=br(own[s],i)
  if j>=len(own[s]):return None
  end=own[s][j];stop=bt[end]
  if stop>limit:return None
  cut=max(bt[i],cuts[br(seen,now)-1]);ahead=D[i][s];capacity=0;hit=[]
  # charge at least the visible queue, and the larger depth tied to placement
  if cut<stop:
   at=br(bt,cut)-1
   if at>i:
    ahead=D[at][s]
    if bt[at]==cut:
     ahead=max(D[t][s] for t in range(max(i,bl(bt,cut)-1),at+1))
   for idx in range(br(ts,cut),bl(ts,stop)):
    side,px,n=tr[idx]
    if side==s and px==p and tn[idx]>now:
     fill=max(0,n-ahead);ahead=max(0,ahead-n)
     if fill:hit.append((ts[idx],fill));capacity+=fill
  nxt=seal(stop)
  assert nxt>now and bn[end]>now
  return stop,nxt,p,sum(B[end-1])/2,capacity,hit
 rusttrace=open(P/f'trace{k}','w')
 recovery=open(P/f'marks{k}.csv','w');rc=csv.writer(recovery)
 times=[100,250,500,1000,2000,5000,10000,30000,60000]
 rc.writerow(['run','id','spell','q','lots','initial','ready_lag','ready_move','hop2','hop3']+[str(t) for t in times])
 @lru_cache(None)
 def tail(t1,mat,q,policy,cost,H):
  end=min(limit,t1+H);sig=1 if q>0 else -1;s=int(q>0);r=abs(q)
  z=br(change,t1);t2=change[z] if z<len(change) else INF
  if policy in ['T2','T3']:
   start=t2
   if policy=='T3':
    j=br(change,t2);start=change[j] if j<len(change) else INF
   now=max(mat,bn[br(bt,start)]) if start<=end else INF
  else:now=mat
  knots=[]
  cash=spread=drift=area=precise=0.;last=t1;last_exact=t1;ng=0;startmark=mid(t1)
  boundary=mid(min(end,t2));second=q*(boundary-startmark) if policy in ['T2','T3'] else 0.
  while r and now<INF:
   i=br(bn,now)-1
   if bt[i]>end:break
   if policy=='floor' and sig*(B[i][s]-cost)<0:
    u=br(own[s],i)
    if u>=len(own[s]):break
    now=bn[own[s][u]];continue
   rec=gen(s,now)
   if not rec or rec[0]>end:break
   stop,nxt,px,M,capacity,hits=rec
   assert stop>=last
   ng+=1;f=min(r,capacity)
   if f:
    knots.extend([stop-last,f,sig*px]);area+=r*r*(stop-last);last=stop
    cash+=sig*f*px;spread+=sig*f*(px-M);drift+=sig*f*(M-startmark)
    left=r
    for t,v in hits:
     if not left:break
     precise+=left*left*(t-last_exact);last_exact=t;left=max(0,left-v)
    r-=f;assert r==left
   now=nxt
  mark=sig*r*mid(end) if r else 0.
  drift-=second
  residual=mark-sig*r*startmark
  if policy in ['T2','T3']:
   drift+=sig*r*(boundary-startmark);residual-=sig*r*(boundary-startmark)
  area+=r*r*(end-last);precise+=r*r*(end-last_exact)
  assert area>=precise and cash+mark-q*startmark==second+drift+spread+residual
  if r:knots.extend([end-last,0,0])
  print(q,cash,area,r,*knots,file=rusttrace)
  return second,drift,spread,residual,cash,mark,area/1e3,precise/1e3,r,(end if r else last)-t1,ng,(INF if r else now),last_exact-t1
 def entry(now,cut,t1,prices,depth,size,which):
  fills=[0,0];q=0;area=0;last=None;first=None;rr=list(depth)
  for j in range(br(ts,cut),bl(ts,t1)):
   s,p,n=tr[j]
   if prices[s]!=p or tn[j]<=now or (which<2 and s!=which):continue
   f=min(size-fills[s],max(0,n-rr[s]));rr[s]=max(0,rr[s]-n)
   if not f:continue
   if first is None:first=ts[j]
   if last is not None:area+=q*q*(ts[j]-last)
   last=ts[j];q+=(1-2*s)*f;fills[s]+=f
  if last is not None:area+=q*q*(t1-last)
  return fills,area/1000,t1-first if first else 0
 header='run id spell now mat t1 seal60 kind design bid ask w q entrycash entrynom initial width jump second drift spread residual cash mark area0 area1 fineleft left elapsed gens closed lastprint initms cover60'.split()
 out=open(P/f'cycles{k}.csv','w');writer=csv.writer(out);writer.writerow(header+['policy','horizon'])
 eligible=[];counts=0
 for i,line in enumerate(X):
  now,mat,typ,dy,w,db,da,tb,ta,qb,qa,bid,ok=map(int,line)
  if not ok:continue
  t1=int(a[i,4]);cut=int(a[i,3]);px=B[br(bn,now)-1]
  assert seal(t1)==mat and sum(B[br(bt,t1)-1])-sum(px)==dy and bt[bid]==a[i,2]
  eligible.append([i,now,mat,t1,seal(t1+60000),bid,typ]);counts+=1
  for design,size,depth,s in [('join',14,(qb,qa),2),('bid',14,(qb,qa),0),('ask',14,(qb,qa),1),('large',100,(qb,qa),2),('front',14,(0,0),2)]:
   if db<=depth[0] and da<=depth[1]:continue
   (b,h),ar,initms=entry(now,cut,t1,px,depth,size,s)
   assert b==(0 if s==1 else min(size,max(db-depth[0],0))) and h==(0 if s==0 else min(size,max(da-depth[1],0)))
   if not b+h:continue
   q=b-h;ec=h*px[1]-b*px[0];nom=h*px[1]+b*px[0];initial=ec+q*mid(t1)
   assert initial==(b+h)*w/2+q*dy/2
   if design=='join' and t1+60000<=limit:
    u=br(change,t1);t2=change[u] if u<len(change) else INF
    j=br(change,t2);t3=change[j] if j<len(change) else INF
    ready=cuts[br(seen,mat)-1]
    def delta(end):return q*(mid(end)-mid(t1)) if end<=limit else ''
    rc.writerow([k,i,bid,q,b+h,initial,ready-t1,delta(ready),delta(t2),delta(t3)]+[delta(t1+t) for t in times])
   first=[k,i,bid,now,mat,t1,seal(t1+60000),typ,design,b,h,w/2,q,ec,nom,initial,(b+h)*w/2,q*dy/2]
   for horizon,H in [('end',10**10),('60s',60000)]:
    if horizon=='60s' and design!='join':continue
    for policy in (['T1','T2','T3','floor'] if design=='join' else ['T1','T2']):
     res=tail(t1,mat,q,policy,px[int(q<0)] if policy=='floor' else 0,H) if q else (0,0,0,0,0,0,0,0,0,0,0,mat,0)
     sec,dr,sp,rs,c,m,area,prec,r,elapsed,ng,closed,lex=res
     assert ec+c+m==initial+sec+dr+sp+rs and closed>=mat
     writer.writerow(first+[sec,dr,sp,rs,c,m,ar,area,prec,r,elapsed,ng,closed,lex,initms,int(t1+60000<=limit),policy,horizon])
 out.close();np.savetxt(P/f'origins{k}',eligible,fmt='%d')
 print(k,counts,gen.cache_info(),tail.cache_info(),flush=True)
if __name__=='__main__':run(int(sys.argv[1]))

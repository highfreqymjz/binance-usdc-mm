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
 fields='cash mark gross nom qty left area exposed peak closed closedsec'.split()
 W=csv.writer(open(P/f'match{k}.csv','w'));W.writerow('run id spell horizon arm entryq eligible live early old initial seconds'.split()+fields)
 origins=[tuple(map(int,row)) for row in np.loadtxt(P.parent/f'cycle_study/origins{k}',dtype=np.int64)]
 for ix,now,mat,t1,_,spell,_ in origins:
  row=X[ix];b,h=map(int,row[5:7]);qb,qa=map(int,row[9:11])
  if b<=qb and h<=qa:continue
  px=B[br(bn,now)-1];ent=[];ahead=[qb,qa];vol=[0,0]
  for j in range(br(ts,int(a[ix,3])),bl(ts,t1)):
   s,p,n=tr[j]
   if px[s]!=p or tn[j]<=now:continue
   f=min(14-vol[s],max(0,n-ahead[s]));ahead[s]=max(0,ahead[s]-n)
   if f:ent.append((ts[j],j,f,p,s));vol[s]+=f
  assert vol==[min(14,max(0,b-qb)),min(14,max(0,h-qa))]
  q=vol[0]-vol[1];s=int(q>0);stop=order(s,now)[3];eligible=abs(q)==14 and stop>t1
  c=order(s,mat)[2];live=eligible and order(s,mat)[0]< (own[s][br(own[s],order(s,now)[0])] if br(own[s],order(s,now)[0])<len(own[s]) else len(B))
  old=[]
  if eligible:
   d=ahead[s]
   for j in range(br(ts,t1),bl(ts,min(stop,limit+1))):
    side,p,n=tr[j]
    if side==s and p==px[s]:
     if n>d:old.append((ts[j],j,n-d,p,s))
     d=max(0,d-n)
  for arm in ['reset','keep','refresh']:
   tail=[];r=abs(q);u=mat
   if eligible and arm!='reset':
    # refresh assumes atomic priority loss at c, preserving unfilled quantity
    tail=list(take(old,r,hi=c if arm=='refresh' and live else INF))
    r-=sum(v[2] for v in tail)
    if arm=='keep' or not live:u=max(mat,seal(stop))
   oldn=len(tail)
   while r and u<INF:
    z=list(take(events(s,u),r));tail+=z;r-=sum(v[2] for v in z)
    nxt=seal(order(s,u)[3]);assert nxt>u;u=nxt
   for H,end in [('end',limit),('60',t1+60000)]:
    if end>limit:continue
    ex=[v for v in tail if v[0]<=end];res=ledger(ent+ex,end)
    sec=((end if res[5] else ex[-1][0] if ex else t1)-t1)/1000
    W.writerow([k,ix,spell,H,arm,q,int(eligible),int(live),sum(v[2] for v in ex[:oldn] if v[0]<=c),sum(v[2] for v in ex[:oldn]),ledger(ent,t1)[2],sec]+res)
 E=csv.writer(open(P/f'early{k}.csv','w'));E.writerow('run id spell arm alive old seconds'.split()+fields)
 for ix,now,_,t1,_,spell,_ in origins:
  legs=[list(take(events(s,now),14)) for s in (0,1)]
  tape=sorted(legs[0]+legs[1])
  if not tape or tape[0][0]>=t1 or tape[0][2]!=14:continue
  t,j,_,_,side=tape[0];s=1-side
  u=max(tn[j],bn[br(bt,t)])
  alive=br(own[s],order(s,now)[0])==br(own[s],order(s,u)[0])
  c=order(s,u)[2];stop=order(s,now)[3]
  for arm in ['keep','atomic','cancel','bound']:
   z=legs[s].copy();nxt=seal(stop)
   if alive and arm!='keep':
    z=[v for v in z if v[0]<=c]
    if arm in ('atomic','bound'):
     z+=list(take(events(s,u),14-sum(v[2] for v in z)))
     if arm=='bound':
      # common-prefix FIFO consistency. Credit old rank only enough to match fresh depth.
      m={};cum=[0,0];z2=[]
      for l,seq in enumerate([legs[s],z]):
       for tt,jj,nn,pp,ss in seq:m.setdefault((tt,jj,pp,ss),[0,0])[l]=nn
      for (tt,jj,pp,ss),ns in sorted(m.items()):
       oldmax=max(cum);cum=[x+y for x,y in zip(cum,ns)]
       if max(cum)>oldmax:z2.append((tt,jj,max(cum)-oldmax,pp,ss))
      z=z2
    else:nxt=seal(min(c,stop))
   old=sum(v[2] for v in z);r=14-old
   while r and nxt<INF:
    w=list(take(events(s,nxt),r));z+=w;r-=sum(v[2] for v in w)
    nxt=seal(order(s,nxt)[3])
   for h,end in [('end',limit),('60',t+60000)]:
    if end>limit:continue
    zz=[v for v in z if v[0]<=end];res=ledger([tape[0]]+zz,end)
    E.writerow([k,ix,spell,arm+h,int(alive),old,((end if res[5] else zz[-1][0])-t)/1000]+res)
 S=csv.writer(open(P/f'account{k}.csv','w'));S.writerow('run cap arm posts cancels seconds'.split()+fields)
 F=csv.writer(open(P/f'fills{k}.csv','w'));F.writerow('run cap arm ms trade lots price side'.split())
 for cap in [14,28,56]:
  for arm in ['common','keep','cancel','atomic','fast','wait']:
   prevlegs=[[],[]]
   def resolve(s,u,r,stop):
    z=[]
    for v,end in prevlegs[s]+[(u,stop)]:
     w=list(take(events(s,v,arm=='common'),r,hi=end));z+=w;r-=sum(x[2] for x in w)
    prevlegs[s]=[]
    return z
   acted=set();pending={};q=posts=cancels=0;e=[]
   for ix,now,*_ in origins:
    before=q
    for s,(u,r,stop) in list(pending.items()):
     if seal(stop)>=now:continue
     z=resolve(s,u,r,stop)
     e+=z;q+=(1-2*s)*sum(v[2] for v in z);del pending[s]
    if arm in ['fast','wait']:
     for side in list(pending):
      u,r,stop=pending[side];s=1-side
      if (side,u) in acted:continue
      z=next(take(events(side,u),r,hi=stop),None)
      if not z or max(tn[z[1]],bn[br(bt,z[0])])>=now:continue
      acted.add((side,u))
      if s not in pending:continue
      v,r,end=pending[s];i,p,c,new=order(s,now)
      if br(own[s],order(s,v)[0])!=br(own[s],i) or end!=order(s,v)[3]:continue
      cancels+=1
      if arm=='wait':pending[s]=(v,r,min(end,c))
      else:prevlegs[s].append((v,c));pending[s]=(now,r,new)
    if abs(q)>abs(before) and arm in ['cancel','atomic']:
     s=int(q>0)
     if s in pending:
      u,r,stop=pending[s];i,p,c,new=order(s,now)
      if br(own[s],order(s,u)[0])==br(own[s],i) and stop==order(s,u)[3]:
       cancels+=1
       if arm=='cancel':pending[s]=(u,r,min(stop,c))
       else:
        # priority reset, no replenishment of traded quantity, retain worst case reservation
        prevlegs[s].append((u,c));pending[s]=(now,r,new)
    for s in (0,1):
     if s not in pending and (1-2*s)*q+14<=cap:
      pending[s]=(now,14,order(s,now,arm=='common')[3]);posts+=1
   for s,(u,r,stop) in pending.items():e+=resolve(s,u,r,stop)
   res=ledger(e,limit);assert res[8]<=cap
   S.writerow([k,cap,arm,posts,cancels,(limit-int(a[origins[0][0],3]))/1000]+res)
   for v in sorted(e):F.writerow([k,cap,arm,*v])
if __name__=='__main__':run(int(sys.argv[1]))

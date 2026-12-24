import sys,csv,math
from pathlib import Path
from itertools import islice
from bisect import bisect_right as br
import numpy as np
P=Path(__file__).resolve().parent
sys.path.insert(0,str(P.parent/'binance-usdc-mm'))
from verification.operating import Ledger,consume,MS
from verification.continuous_cash import exact
runs=['seven','second','native']+['core'+str(i) for i in [3,5,6,7,8,9,10,11,12,13,14]]
w=csv.writer(open('instant.csv','w'));w.writerow('run clock delay sweep late mode commands joins cancels fills lots through peak left area closed open total half drift mark1s markedlots'.split())
u=csv.writer(open('instant_timing.csv','w'));u.writerow('run n core50 core95 interval50 interval95 upper50 upper95'.split())
fout=csv.writer(open('mark.csv','w'));fout.writerow('run clock sweep late mode tradeMs size price side lag pre now m10 m50 m100 m250 m500 m1000 m5000'.split())
def run(r):
 root=P.parent/r
 probes=[tuple(map(int,l.split())) for l in open(root/'clock.tsv') if len(l.split())==3]
 hi=10**18;lo=-10**18;ix=0;books=[];times=[];trades=[];plan=[];tim=[];prev=None;h=m=0
 with open(root/'wire10.tsv') as raw,open(root/'data10/stages.tsv') as ss,open(root/'data10/visibility.tsv') as vs:
  for line,stage,vis in zip(raw,islice(ss,2,None),islice(vs,2,None),strict=True):
   _,vis0,wall,*_=map(int,vis.split());done=int(stage.split()[4]);clock=done+wall-vis0
   while ix<len(probes) and probes[ix][2]<=clock:
    l,s,b=probes[ix];hi=min(hi,(s+1)*MS-l);lo=max(lo,s*MS-b);ix+=1
   _,recv,t,k,b,a,B,A,side,p,q,nq=line.split();t=int(t)*MS
   if k=='aggTrade':trades.append((t,int(side),exact(p,100),exact(nq,1000)))
   if k!='bookTicker':continue
   px=(exact(a,100),exact(b,100));d=(exact(A,1000),exact(B,1000));times.append(t);books.append((px,d))
   if not ix:continue
   assert hi>=lo
   h=max(h,t,clock+hi);m=max(m,t,clock+(hi+lo)//2)
   tim.append(((done-vis0)/MS,(hi-lo)/MS,(h-t)/MS))
   regime=int(d[0]>2*d[1])-int(d[1]>2*d[0])
   if (px,regime)!=prev:
    plan.append((h,m,px,regime,prev is None or px!=prev[0],t));prev=px,regime
 assert times==sorted(times) and trades and sorted(t for t,*_ in trades)==[t for t,*_ in trades]
 u.writerow([r,len(tim),*np.percentile(tim,[50,95],axis=0).T.flatten()])
 end=min(times[-1],trades[-1][0]);final=sum(books[br(times,end)-1][0])
 def play(clock,delay,sweep,late,mode):
  book=[None,None];ledger=Ledger();i=joins=cancels=fills=lots=through=half=mark=marked=0
  prevpx=None;prevreg=None;commands=0;cap=mode not in ['blind','blindcut']
  for t,s,p,n in trades:
   at=t+(MS-1 if late else 0)
   if at>=end:break
   while i<len(plan) and plan[i][clock]+delay*MS<at:
    row=plan[i];i+=1;when=row[clock]+delay*MS;px,reg,move=row[2:5]
    if not move and mode in ('blind','base'):continue
    commands+=1
    touch,depth=books[br(times,when)-1]
    for a in [0,1]:
     sign=2*a-1;inv=ledger.q*sign
     reduce=cap and inv<0
     thin=sign*reg>0
     allowed=mode in ('blind','base','all') or reduce or (not thin and (mode!='thick' or sign*reg<0))
     if book[a]:
      if book[a][0]==px[a] and (allowed or mode=='entry'):continue
      book[a]=None;cancels+=1
     if not allowed or (cap and inv+14>28):continue
     if mode in ('blind','blindcut') and prevpx and px[a]==prevpx[a] and (mode=='blind' or (sign*prevreg<=0)):continue
     if px[a]!=touch[a] or (book[1-a] and sign*(px[a]-book[1-a][0])>=0):continue
     book[a]=[px[a],depth[a],14,i];joins+=1
    prevpx,prevreg=px,reg
   if book[s] is None or not n:continue
   price,_,_,gen=book[s];f=consume(book[s],s,p,n,sweep)
   if f:
    ledger.fill(at,s,price,f,gen);lots+=f;fills+=1;through+=f*(price!=p)
    mid=sum(books[br(times,t)-1][0])/2;half+=f*(2*s-1)*(mid-price)
    z=[(2*s-1)*(sum(books[br(times,t+ms*MS)-1][0])/2-price) if t+ms*MS<end else '' for ms in [-1,0,10,50,100,250,500,1000,5000]]
    fout.writerow([r,clock,sweep,late,mode,t//MS,f,price,s,(at-plan[gen-1][clock])/MS,*z])
    if t+1000*MS<end:
     mark+=f*(2*s-1)*(sum(books[br(times,t+1000*MS)-1][0])/2-price);marked+=f
    if not book[s][2]:book[s]=None
  z=ledger.mark(end,final)
  assert (not cap or z['peak']<=28) and lots==2*z['completed']+z['open_lots']
  w.writerow([r,clock,delay,sweep,late,mode,commands,joins,cancels,fills,lots,through,z['peak'],abs(z['position']),z['exposure'],z['closed'],z['open_mark'],z['marked'],half*1e-5,z['marked']-half*1e-5,mark,marked])
 for c,delay,late in [(5,0,0),(5,0,1),(0,0,0)]:
  for sw in [0,1]:
   for mode in ['base','cut','blind']:play(c,delay,sw,late,mode)
 print(r,flush=True)
for r in runs:run(r)

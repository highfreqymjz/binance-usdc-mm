import json,csv,sys
from collections import deque
from pathlib import Path
from bisect import bisect_right as br
from itertools import islice
import numpy as np
P=Path(__file__).resolve().parent
runs=['seven','second','native']+['core'+str(i) for i in [3,5,6,7,8,9,10,11,12,13,14]]
MS=10**6;ds=[0,1,3,5,10,20,40]
def price(p):return int(p.replace('.','')) if len(p.split('.')[-1])==2 else round(float(p)*100)
def qty(q):return round(float(q)*1000)
def run(r):
 root=P.parent/r
 if (root/'bridge').exists():
  snap,wrap=map(json.loads,open(root/'bridge'));first=wrap['data']
 else:
  with open(root/'data/native.tsv') as f:
   snap=json.loads(next(f).split('\t',3)[-1]);first=None
   for l in f:
    d=json.loads(l.split('\t',3)[-1])['data']
    if d['e']=='depthUpdate' and d['u']>=snap['lastUpdateId']:first=d;break
 assert first['U']<=snap['lastUpdateId']<=first['u']
 book=[{price(p):qty(q) for p,q in snap[name]} for name in ('bids','asks')]
 bounds=min(book[0]),max(book[1]);size=list(map(len,book))
 def update(d):
  for b,key in zip(book,'ba'):
   for p,n in d[key]:
    x=price(p);v=qty(n)
    if v:b[x]=v
    else:b.pop(x,None)
 update(first);anchorbook=[b.copy() for b in book];history=deque([(first['T'],[{},{}])]);u=first['u'];prevT=first['T'];touch=None;bt=[];mid=[];B=[];ts=[];tr=[];plans=[];legs=[];sealed=[];changes=[];snapbase=[b.copy() for b in book];mature=[b.copy() for b in book];ii=jj=0;timing=[prevT];last=0;agg=None;nb=0;miss=0;stale=0
 probes=[tuple(map(int,l.split())) for l in open(root/'clock.tsv') if len(l.split())==3]
 h=10**18;ix=0
 with open(root/'stream.jsonl') as f,open(root/'data10/stages.tsv') as ss,open(root/'data10/visibility.tsv') as vs:
  hdr=next(ss);assert list(map(int,next(ss).split()[5:8]))==[u,max(book[0]),min(book[1])]
  for raw,stage,vis in zip(f,ss,islice(vs,2,None),strict=True):
   d=json.loads(raw)['data'];assert d['s']=='ETHUSDC'
   kind=d['e'];t=d['T']
   if kind=='bookTicker':
    touch=(price(d['b']),price(d['a']));depth=(qty(d['B']),qty(d['A']));seq=d['u']
    bt.append(t);mid.append(sum(touch)/2);B.append((*touch,*depth))
   elif kind=='aggTrade':
    assert agg==None or agg+1==d['a'];agg=d['a']
    ts.append(t);tr.append((t,1-int(d['m']),price(d['p']),qty(d['nq'])))
   elif kind=='depthUpdate':
    assert d['pu']==u and d['u']>u and t>=prevT
    s=list(map(int,stage.split()));_,v,wall,*_=map(int,vis.split());now=s[4];clock=now+wall-v
    while ix<len(probes) and probes[ix][2]<=clock:
     a,m,b=probes[ix];h=min(h,(m+1)*MS-a);ix+=1
    orig=[{price(p):book[j].get(price(p),0) for p,n in d[key]} for j,key in enumerate('ba')]
    update(d);u=d['u'];nb+=1;bb=(max(book[0]),min(book[1]))
    assert [u,*bb]==s[5:8],(r,u,bb,s[5:8])
    changes.append([{p:book[j].get(p,0) for p in orig[j]} for j in (0,1)]);timing.append(t)
    while ts and ii<len(changes) and timing[ii+1]<ts[-1]:
     for j in (0,1):mature[j].update(changes[ii][j])
     ii+=1
    while jj<ii and timing[jj+1]<=timing[ii]-1000:
     for j in (0,1):snapbase[j].update(changes[jj][j])
     jj+=1
    prior=prevT;prevT=t
    while len(history)>1 and history[1][0]<=t-1000:
     history.popleft();_,oldchg=history[0]
     for j in (0,1):
      anchorbook[j].update(oldchg[j])
    history.append((t,[{p:book[j].get(p,0) for p in orig[j]} for j in (0,1)]))
    if not ix or touch is None:continue
    ahead=seq>u;stale+=int(ahead);px=touch if ahead else bb
    c=max(last,t,bt[-1],(clock+h)//MS);last=c
    if px[0]-44<bounds[0] or px[1]+44>bounds[1]:
     miss+=1;continue
    hist=mid[max(0,br(bt,t-1000)-1)];recent=mid[max(0,br(bt,t-250)-1)]
    plans.append([now,c,t,px[0],px[1],sum(px)/2-hist,sum(px)/2-recent,bt[-1]-t])
    # use cumulative band changes over about 1s. Include only known prints through previous depth tick.
    left=history[0][0]
    volume={}
    for tt,ss0,px0,q0 in tr[br(ts,left):br(ts,t)]:
     volume[ss0,px0]=volume.get((ss0,px0),0)+q0
    vol={}
    for tt,side0,p0,v0 in tr[br(ts,timing[jj]):br(ts,timing[ii])]:
     vol[side0,p0]=vol.get((side0,p0),0)+v0
    for j in (0,1):
     sign=1-2*j;b=book[j]
     for dist in ds:
      p=px[j]-sign*dist
      band=range(p,p-sign*5,-sign)
      old=sum(anchorbook[j].get(x,0) for x in band)
      new=sum(b.get(x,0) for x in band)
      service=sum(volume.get((j,x),0) for x in band)
      queue=depth[j] if ahead and dist==0 else b.get(p,0)
      sealed.append([t-timing[ii],timing[ii]-timing[jj],sum(snapbase[j].get(x,0) for x in band),sum(mature[j].get(x,0) for x in band),sum(vol.get((j,x),0) for x in band)])
      legs.append([queue,old,new,service])
 assert sorted(ts)==ts and sorted(bt)==bt
 np.savez_compressed(P/(r+'-long.npz'),sealed=np.array(sealed).reshape(-1,2,len(ds),5),bt=bt,B=B,tr=tr,plans=np.array(plans,dtype=object)[:,1:].astype(float),now=np.array(plans,dtype=object)[:,0].astype('i8'),legs=np.array(legs).reshape(-1,2,len(ds),4))
 row=[r,*size,*bounds,nb,len(plans),miss,stale,len(tr),bt[0],bt[-1]]
 print(*row,flush=True);return row
if __name__=='__main__':
 for r in sys.argv[1:] or runs:
  with open(r+'.longaudit','w') as a:csv.writer(a).writerow(run(r))

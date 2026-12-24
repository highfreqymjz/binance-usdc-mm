from pathlib import Path
import numpy as np,sys,csv,collections
P=Path(__file__).resolve().parent
def run(k,tag):
 z=np.load(P/f'{tag}{k}.npz');a=z['rows'];y=z['y'];ix=z['ix'];end,M=z['end'];e=collections.defaultdict(list)
 for i,j,*v in z['fills'].tolist():e[i,j].append(v)
 t,mat,m,spell,g,rev=a[:,:6].T
 start=np.r_[0,1+np.where(np.diff(spell))[0]];length=np.diff(np.r_[start,len(t)])
 block=np.repeat((t[start]-t[0])//60000000000,length)
 last=np.maximum.reduceat(m,np.r_[0,1+np.where(np.diff(block))[0]])
 blocks=np.unique(block);ready=np.searchsorted(np.maximum.accumulate(last),t,side='left')
 B=len(blocks);b=np.searchsorted(blocks,block)
 assert np.all((ready==0)|(np.maximum.accumulate(last)[np.maximum(0,ready-1)]<t))
 assert np.all(ready<=b)
 cost=np.stack([y[...,0],y[...,0]-.00005*y[...,1]-.005*y[...,2]],-1)
 # table by mature block count, market group, action, inventory knot, scenario
 def table(equal):
  w=np.repeat(1/length,length) if equal else np.ones(len(t))
  N=np.zeros((B,9,2));V=np.zeros((B,9,10,5,2))
  np.add.at(N,(b,g),np.stack([w,w*rev],1))
  np.add.at(V,(b[ix],g[ix]),cost*w[ix,None,None,None])
  N=N[:,:,[0]*6+[1]*4,None,None]
  mu=np.zeros((B+1,9,10,5,2));se=np.zeros_like(mu)
  for h in range(1,B+1):
   n=N[:h];v=V[:h];G=n.sum(1,keepdims=True);Y=v.sum(1,keepdims=True)
   alpha=1/np.sqrt(np.maximum(G.sum(0),1))
   W=n+alpha*G;R=v+alpha*Y;den=np.maximum(W.sum(0),1e-12)
   mu[h]=R.sum(0)/den
   se[h]=np.sqrt(((R-W*mu[h])**2).sum(0)*h/max(h-1,1))/den
  return mu,se
 base,_=table(False);mu,se=table(True)
 for fee in [0,1]:
  for mode in ['fixed','point','spell','flat','guard','small']:
   mean=base if mode=='point' else mu
   guard=mode in ['guard','flat','small']
   score=mean[:,:,:,:,fee]-(se[:,:,:,:,fee] if guard else 0)
   if guard:score[:2]=0
   ok=m<2**62
   for action in [0,1,4,6,7,8,9]:
    mask=ok & ((rev==1) if action>=6 else True)
    pred=score[ready,g,action,2];flag=mask&(pred>1e-9)
    actual=np.zeros(len(t));actual[ix]=cost[:,action,2,fee]
    if mode in ['point','spell','guard']:
     F.writerow([tag,k,fee,mode,action,sum(mask),sum(flag),np.count_nonzero(actual[flag]),len(np.unique(spell[flag&(actual!=0)])),mean[ready[flag],g[flag],action,2,fee].sum(),actual[flag].sum()])
   q=lasttime=lock=cash=A=nom=lots=peak=0;used=set();count=np.zeros(12,int);hold=0
   def scores(i):
    u=2 if mode=='flat' else (q+28)/14
    lo=min(int(u),3);v=score[ready[i],g[i]]
    return v[:,lo]+(u-lo)*(v[:,lo+1]-v[:,lo])
   for i,now in enumerate(t):
    if now<=lock:continue
    ref=int(q>0) if q else -1
    if mode=='fixed':act=4 if abs(q)<=14 else ref
    else:
     s=scores(i)
     # insist on improvement over the reduction benchmark when adding risk
     if q and guard and ready[i]<2:act=ref
     else:
      act=ref;best=s[ref] if q else 0.
      if q and guard:
       u=2 if mode=='flat' else (q+28)/14;lo=min(int(u),3)
       err=se[ready[i],g[i],ref,:,fee]
       best+=2*(err[lo]+(u-lo)*(err[lo+1]-err[lo]))
      for j in [0,1,4,2,3,5]:
       if mode=='small' and j in (2,3,5):continue
       r=28 if j in (2,3,5) else 14
       if (j in (0,2,4,5) and q+r>28) or (j in (1,3,4,5) and q-r< -28):continue
       if s[j]>best+1e-9:best=s[j];act=j
    if act<0:continue
    j=act;u=i
    if act<2 and act!=ref and i+1<len(t) and rev[i+1]:
     u=i+1;v=scores(u)[6+2*act:8+2*act]
     j=6+3*act+(1+v.argmax() if v.max()>1e-9 else 0)
    lock=mat[u];assert lock>t[u];count[j]+=1
    for tt,id0,f,p,side in sorted(e[u,j]):
     assert id0 not in used and lasttime<=tt<=end;used.add(id0)
     A+=q*q*(tt-lasttime);hold+=(q!=0)*(tt-lasttime);lasttime=tt
     v=f*(1-2*side);q+=v;cash-=v*p;nom+=f*p;lots+=f;peak=max(peak,abs(q));assert peak<=28
     L.writerow([tag,k,fee,mode,i,u,j,tt,id0,f,p,side,q])
   A=(A+q*q*(end-lasttime))/1000;hold=(hold+(q!=0)*(end-lasttime))/1000
   G=cash+q*M
   W.writerow([tag,k,fee,mode,len(t),len(start),lots,q,peak,A,hold,cash*1e-5,q*M*1e-5,nom*1e-5,G*1e-5,(G-fee*(.00005*nom+.005*A))*1e-5,*count])
 print(tag,k,flush=True)
def writer(name,header):
 f=open(P/(sys.argv[1]+name+'.csv'),'w');files.append(f);w=csv.writer(f);w.writerow(header.split());return w
files=[]
W=writer('accounts','tag run fee mode n spells lots left peak area held cash mark turnover gross net b14 a14 b28 a28 both14 both28 cb kb rb ca ka ra')
F=writer('forecast','tag run fee mode action available chosen changed spells pred actual')
L=writer('ledger','tag run fee mode i u act t trade f p side q')
for k in map(int,sys.argv[2:]):
 for tag in 'mv':run(k,tag)
for f in files:f.close()

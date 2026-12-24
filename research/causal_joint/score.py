import numpy as np,sys,json,csv
from pathlib import Path
from collections import Counter,defaultdict
from itertools import islice
O=Path(__file__).resolve().parent;R=O.parent
sys.path.insert(0,str(R/'binance-usdc-mm'))
from verification.packet_support import packets
from verification.continuous_cash import read
def moment(f,y):
 b,a=f.T
 return np.column_stack([b,a,b*y,a*y,b*b,a*a,b*a,y,y*y])
def frozen(k,cut):
 root=R/f'core{max(k-1,8)}'
 B,T,_=read(root)
 if k==8:
  with open(root/'wire10.tsv') as w,open(root/'data10/stages.tsv') as s:
   n=Counter(l.split()[3] for l,v in zip(w,islice(s,2,None),strict=True) if int(v.split()[4])<cut)
  B=B[:n['bookTicker']];T=T[:n['aggTrade']]
 else:assert B[-1][1]<cut
 c=Counter();packets(B,T,14,c)
 rows=defaultdict(Counter)
 for (h,b,a,j,t),w in c.items():rows[h][min(14,b),min(14,a),j/2,t]+=w
 p=Counter({(0,0):1.});v=np.zeros(9);mass=0
 for b in range(15):
  for a in range(15):
   if not p[b,a]:continue
   r=rows[int(b>0)+2*int(a>0)]
   l=sum(w for (x,y,j,t),w in r.items() if t or (x and b<14) or (y and a<14))
   assert l>0
   for (x,y,j,t),w in r.items():
    pr=p[b,a]*w/l
    if t:
     v+=pr*np.array([b,a,b*j,a*j,b*b,a*a,b*a,j,j*j]);mass+=pr
    elif (x and b<14) or (y and a<14):p[min(14,b+x),min(14,a+y)]+=pr
 assert abs(mass-1)<1e-9
 if k==12:
  with open(root.parent/'core12/data/conditional.jsonl') as f:ref=json.loads(next(f))[2]
  assert np.allclose(v,np.array(ref)[[0,1,4,5,2,3,6,7,8]])
 return v
def roll(k):
 f=np.load(O/f'c{k}.npz');a=f['a'];now,mat=f['times'].T;N=len(a)
 assert np.all(np.diff(mat)>=0) and np.all(now<mat)
 cut=now[0]+(300*10**9 if k==8 else 0);j0=frozen(k,cut)
 # A = age octave. H = visible service mask. K = normalized excitation, no fitted threshold.
 age=np.floor(np.log2(1+a[:,3]-a[:,2])).astype(int)
 h=a[:,5].astype(int);t=a[:,6].astype(int)
 def split(x):
  total=x.sum(1);prior=(total.cumsum()-total)/np.maximum(1,np.arange(N))
  return (x[:,0]>x[:,1]).astype(int)+2*(total>prior)
 K=split(a[:,21:23]);M=split(a[:,25:27]);P=split(a[:,23:25])
 feat=dict(A=age,H=h,K=K,T=t,M=M,P=P)
 y=a[:,7];width=a[:,8]
 def label(d):return moment(np.clip(d,0,14),y)
 full=label(a[:,9:11]);rem=label(a[:,11:13]);tie=label(a[:,13:15]);back=label(a[:,11:13]-a[:,15:17])
 # all matured direct records; J1 uses one full observation per visible generation
 origin=np.searchsorted(mat,now,side='left')
 assert np.all(origin<=np.arange(N))
 valid=(now>=cut)&(np.cumsum(t==0)[np.maximum(0,origin-1)]>0)&(origin>0)
 print(k,'valid',valid.sum(),'late',sum(valid&(a[:,4]<=a[:,3])),'J0',j0[:4].round(4),flush=True)
 for tag,target in [('front',rem),('display',back),('inclusive',tie)]:
  # J0/J1 only comparable on the front target
  cache={}
  def pred(s):
   if s in cache:return cache[s]
   source=full if s[0]=='F' else target
   if len(s)==1:
    cum=np.vstack([np.zeros(9),source.cumsum(0)])
    val=cum[origin]/np.maximum(1,origin[:,None]);n=origin
   else:
    parent,n0=pred(s[:-1]);val=parent.copy();n=np.zeros(N)
    key=np.zeros(N,dtype=int)
    for c in s[1:]:key=key*128+feat[c]
    for g in np.unique(key):
     I=np.flatnonzero(key==g)
     m=np.searchsorted(I,origin[I]);n[I]=m
     weight=np.sqrt(np.maximum(1,n0[I]))[:,None]
     cum=np.vstack([np.zeros(9),source[I].cumsum(0)])
     val[I]=(cum[m]+weight*parent[I])/(m[:,None]+weight)
   cache[s]=(val,n);return cache[s]
  names=['R','RA','RH','RK','RAH','RAK','RHK','RAHK','RAHM','RAHMK','RAHKP','RT','RTA','RTAH','RTAHK']
  if tag=='front':names+=['F','FA','FAH','FAHK']
  models={s:pred(s)[0] for s in names}
  if tag=='front':
   count=np.r_[0,(t==0).cumsum()][origin]
   models['J1']=np.vstack([np.zeros(9),(full*(t==0)[:,None]).cumsum(0)])[origin]/np.maximum(1,count[:,None])
   models['J0']=np.broadcast_to(j0,rem.shape)
  np.savez_compressed(O/f'{tag}{k}',**{s:v[valid] for s,v in models.items()},actual=target[valid],time=now[valid],mat=mat[valid],width=width[valid],kind=t[valid],mask=h[valid],age=age[valid],late=(a[:,4]<=a[:,3])[valid],spell=a[valid,-1])
if __name__=='__main__':
 for k in range(8,13):roll(k)

from stats import *
from bisect import bisect_right,bisect_left
from decimal import Decimal
from itertools import islice
def check(k):
 x=np.loadtxt(f'input{k}',dtype=np.int64);a,v=load(k);I=np.flatnonzero(x[:,-1]);n=len(I)
 # reconstruct raw labels with separate stream pointers
 root=Path('..')/f'core{k}'; book=[];trades=[];changes=[];price=None
 with open(root/'wire10.tsv') as w,open(root/'data10/stages.tsv') as stages:
  for l,st in zip(w,islice(stages,2,None),strict=True):
   _,_,t,kind,b,ask,B,A,m,p,q,nq=l.split();done=int(st.split()[4])
   if kind=='bookTicker':
    pp=(int(Decimal(b)*100),int(Decimal(ask)*100))
    if pp!=price:changes.append((done,int(t),pp))
    price=pp;book.append((int(t),done,pp))
   if kind=='aggTrade':trades.append((int(t),done,1-int(m),int(Decimal(p)*100),int(Decimal(nq)*1000)))
 ct=[u[0] for u in changes];bt=[u[0] for u in book];ts=[u[0] for u in trades]
 for i in I:
  now,mat,typ,dy,w=x[i,:5];c=bisect_right(ct,now);p=changes[c-1][2];stop=changes[c][1]
  u=bisect_right(bt,stop);j=bisect_right(ts,stop)
  assert mat==max(book[u][1],trades[j][1]) and sum(book[u-1][2])-sum(p)==dy and p[1]-p[0]==w
  assert min(p)*14>=2000000
 raw=np.load(root.parent/'causal_joint'/f'c{k}.npz')['a']
 for i in I:
  now=x[i,0];c=bisect_right(ct,now);p=changes[c-1][2];stop=changes[c][1];cut=raw[i,3];d=[0,0];tie=[0,0]
  for t,done,s,px,z in trades[bisect_right(ts,cut):bisect_right(ts,stop)]:
   if done>now and px==p[s]:
    tie[s]+=z
    if t<stop:d[s]+=z
  assert d==list(x[i,5:7]) and tie==list(x[i,7:9])
 for j in np.linspace(0,n-1,51).astype(int):
  r=x[I[j]];h=x[x[:,1]<r[0]]
  for s in [0,1]:
   hist=h[:,5+s];y=h[:,3]*(.5-s);prior=(h[:,2]==r[2])+1/np.sqrt(len(h));prior/=prior.sum()
   q=r[9+s]
   for tag,pos,size in [('0:14',0,14),('100:100',100,100),('join:1000',q,1000)]:
    o=v[j+s*n,names.index(tag)]
    f=np.clip(hist-pos,0,size);edge=r[4]/2+y
    target=[pos,size,prior@(f>0),prior@f,prior@(f*y),prior@(f*edge),prior@(f==size),prior@((f==size)*edge)]
    assert np.allclose(o,target,atol=1e-7)
 print(k,len(I),'checked')
for k in range(8,13):check(k)

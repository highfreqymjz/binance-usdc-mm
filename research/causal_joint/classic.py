from score import *
from bisect import bisect_left as bl,bisect_right as br
from verification.matching import calibration,MS
def classic(k):
 root=R/f'core{k}';B,T,_=read(root);hi=calibration(root)[1]
 with open(root/'wire10.tsv') as w,open(root/'data10/stages.tsv') as s:
  seen=[int(z.split()[4]) for l,z in zip(w,islice(s,2,None),strict=True) if l.split()[3]=='aggTrade']
 bt=[x[0] for x in B];ts=[x[0] for x in T];changes={};prior=None
 for t,_,p,_ in B:
  if prior and prior!=p:changes[t]=p
  prior=p
 mat=[];f=[];y=[]
 for t,u in zip(changes,list(changes)[1:]):
  if u>=min(bt[-1],ts[-1]):break
  p=changes[t];v=[0,0]
  for _,i,price,n in T[br(ts,t):bl(ts,u)]:
   if p[i]==price:v[1-i]+=n
  f.append(v);y.append((sum(changes[u])-sum(p))/2)
  mat.append(max(seen[br(ts,u)],B[br(bt,u)][1]-hi))
 g=moment(np.minimum(f,14),np.array(y));assert len(g)==[7731,4156,3211,6213,6508][k-8]
 assert np.all(np.diff(mat)>=0)
 with np.load(O/f'front{k}.npz') as z:d=dict(z)
 n=np.searchsorted(mat,d['time']);print(k,len(g),n.min(),g.mean(0)[:4])
 assert n.min()>0
 d.setdefault('anchor',d['J1']);d['J1']=g.cumsum(0)[n-1]/n[:,None]
 np.savez_compressed(O/f'front{k}',**d)
if __name__=='__main__':
 for k in range(8,13):classic(k)

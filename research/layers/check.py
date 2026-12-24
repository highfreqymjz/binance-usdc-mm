from build import *
from collections import defaultdict
from itertools import groupby
from operator import itemgetter
W=csv.writer(open('checks.csv','w'));W.writerow('run paths fills'.split())
Q=csv.writer(open('support.csv','w'));Q.writerow('run d forecastN filled tradeBacked lots meanGain1s gross5s'.split())
def key(x):return x['run'],x['sweep'],x['rule'],x['dist']
accounts={key(x):x for x in csv.DictReader(open('accounts.csv'))}
seen=set()
for r,group in groupby(csv.DictReader(open('ledger.csv')),itemgetter('run')):
 z=np.load(r+'.npz');tr=z['tr'];x=z['plans'];B=z['B'];bt=z['bt'];L=z['legs'];end=min(bt[-1],tr[-1,0])-1;M=np.sum(B[br(bt,end)-1,:2])/2
 nf=paths=0
 for k,rows in groupby(group,key):
  assert k not in seen;seen.add(k);paths+=1
  paid=area=last=q=lots=0;used=set()
  for v in rows:
   i,h,t,s,p,f=[int(v[a]) for a in ['i','trade','time','side','price','fill']]
   sign=1-2*s;depth=int(k[-1]) if q*sign>=0 else 0
   tt,side,px,n=tr[h];assert t==tt and side==s and f<=n and h not in used and last<=t<=end
   assert (p==px or k[1]=='1' and (px-p)*sign<0) and x[i,0]<t and (i+1==len(x) or t<=x[i+1,0])
   assert p in [x[i,2+s],x[i,2+s]-sign*int(k[-1])]
   used.add(h);area+=q*q*(t-last);paid+=sign*p*f;q+=sign*f;last=t;lots+=f;nf+=1
   assert q==int(v['inventory']) and abs(q)<=28
  area+=q*q*(end-last)
  assert np.allclose([lots,abs(q),area/1000,(q*M-paid)*1e-5],[float(accounts[k][a]) for a in ['lots','residual','area','total']])
 W.writerow([r,paths,nf])
 a=np.load(r+'-fills.npz');i,s,d,h,t,p,f,g,b=a['rows'].T
 for dist in ds:
  u=ds.index(dist);_,old,new,sv=L[:,:,u].transpose(2,0,1)
  sign=np.array([1,-1])
  valid=(x[:,0]+6000<end)&(x[:,1]>=bt[0]+1000)
  gate=valid[:,None]&(x[:,4,None]*sign<=-5)&(x[:,5,None]*sign>=0)&(new+sv>old)
  sel=(d==u)&(g>0)&(t<=a['life'][i,0])&gate[i,s];h0=i[sel]*2+s[sel]
  backed=sv[i[sel],s[sel]]>0
  Q.writerow([r,dist,gate.sum(),len(np.unique(h0)),len(np.unique(h0[backed])),sum(g[sel]),g[sel]@a['edges'][sel,3],g[sel]@a['edges'][sel,4]])
for k in accounts:assert k in seen or float(accounts[k]['lots'])==0
print(len(accounts),len(seen))

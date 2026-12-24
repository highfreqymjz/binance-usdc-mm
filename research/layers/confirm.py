from build import *
from collections import defaultdict
sys.path.insert(0,str(P.parent/'binance-usdc-mm'))
from verification.operating import Ledger
out=csv.writer(open('confirmed.csv','w'))
header='set sweep rule d origins hits lots mean10 mean1s mean5s accountLots left total wins minusbest'.split()
out.writerow(header)
data=defaultdict(list)
for r in runs:
 a=np.load(r+'.npz');z=np.load(r+'-long.npz');f=np.load(r+'-fills.npz')
 for key in ['plans','bt','tr','now']:assert np.array_equal(a[key],z[key])
 t=a['plans'];bt=a['bt'];life=f['life'];end,M=f['terminal'];E=f['edges'];L=z['sealed']
 age,span,old,new,V=[L[:,:,:,j] for j in range(5)];side=np.array([1,-1])[None,:,None]
 # confirmed history within 1s of current depth, fixed price band previously consumed
 base=(age<=1000)&(span>=1000)&(V>0)
 hit=t[:,4,None,None]*side<=-5;slow=t[:,5,None,None]*side>=0
 add=new+V>old
 full=(life[:,0]>=0)&(t[:,0]+6000<end)&(t[:,1]>=bt[0]+1000)
 rows=f['rows'];I,S,D,H,T,P0,F,G,B=rows.T
 for sw,vol in enumerate([F,G]):
  maybe=(vol>0)&(T<=life[I,0])&(t[I,1]>=bt[0]+1000)
  events=defaultdict(lambda:defaultdict(list))
  for idx in np.flatnonzero(maybe):
   events[int(I[idx])][int(S[idx]),int(D[idx])].append((int(H[idx]),int(T[idx]),int(P0[idx]),int(vol[idx])))
  for name,gate in dict(plus=base&add,other=base&~add,shockPlus=base&add&hit,shockOther=base&~add&hit,recover=base&hit&slow&add,stable=base&hit&slow&(new>=old)).items():
   pick=full[I]&maybe&gate[I,S,D]
   for u,dist in enumerate(ds):
    mask=pick&(D==u);v=vol[mask];g=gate[:,:,u].tolist()
    led=Ledger();lots=0
    for i,opts in events.items():
     todo=[]
     for s in (0,1):
      inv=led.q*(1-2*s)
      depth=0 if inv<0 else u if inv<=14 and g[i][s] else -1
      for h,at,p,n in opts.get((s,depth),[]):todo.append((h,at,p,n,s))
     for h,at,p,n,s in sorted(todo):
      led.fill(at*MS,1-s,p,n,i);lots+=n
    m=led.mark(int(end)*MS,int(M*2));assert m['peak']<=28
    row=[gate[full,:,u].sum(),len(np.unique(I[mask]*2+S[mask])),v.sum(),*(v@E[mask][:,[1,3,4]]),lots,abs(led.q),m['marked']]
    for group in ['all',r,'later' if r in ('core13','core14') else 'earlier']:data[group,sw,name,dist].append(row)
for key,d in data.items():
 x=np.array(d);u=x.sum(0);u[3:6]/=u[2] if u[2] else np.nan
 out.writerow([*key,*np.round(u,6),sum(x[:,-1]>0),round(u[-1]-max(x[:,-1]),6)])

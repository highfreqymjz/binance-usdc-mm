from build import *
sys.path.insert(0,str(P.parent/'binance-usdc-mm'))
from verification.operating import Ledger
from collections import defaultdict
def writer(name,h):
 f=open(name+'.csv','w');files.append(f);w=csv.writer(f);w.writerow(h.split());return w
files=[]
audit=writer('audit','run bids asks floor ceiling updates usable missed tickerAhead trades first last')
w=writer('stats','run life sweep rule dist n hits lots through unique now ms10 ms100 ms1000 ms5000 up recovery')
a=writer('accounts','run sweep rule dist lots through peak residual area paired open total cycles')
l=writer('ledger','run sweep rule dist i trade time side price fill inventory')
for r in runs:
 audit.writerow(next(csv.reader(open(r+'.audit'))))
 z=np.load(r+'.npz');x=z['plans'];L=z['legs'];n=len(x);bt=z['bt'];tr=z['tr']
 f=np.load(r+'-fills.npz');life=f['life'];limit,M=f['terminal'];rows=f['rows'];E=f['edges']
 I,S,D,H,T,px,F,G,B=rows.T
 shock=x[:,4,None,None]*[ [1],[-1] ]<=-5
 slow=x[:,5,None,None]*[ [1],[-1] ]>=0
 old=L[:,:,:,1];new=L[:,:,:,2];srv=L[:,:,:,3];pos=new+srv>old
 all0=np.ones_like(pos,dtype=bool)
 gates={'all':all0,'empty':L[:,:,:,0]==0,'occupied':L[:,:,:,0]>0,'plus':pos,'other':~pos,'hitPlus':pos&(srv>0),'shock':shock&all0,'shockPlus':shock&pos,'shockOther':shock&~pos,'pause':shock&slow&all0,'recover':shock&slow&pos,'pauseOther':shock&slow&~pos}
 valid=(life[:,0]>=0)&(x[:,0]+6000<limit)&(x[:,1]>=bt[0]+1000)
 for sw,vol in enumerate((F,G)):
  for hz in [0,1]:
   pick=(vol>0)&(T<=life[I,hz])&valid[I]
   i,s,d,h,v,b=I[pick],S[pick],D[pick],H[pick],vol[pick],B[pick];edge=E[pick];assert np.isfinite(edge).all()
   for rule,gate in gates.items():
    ok=gate[i,s,d];N=gate[valid].sum((0,1))
    for u,dist in enumerate(ds):
     j=ok&(d==u);f0=v[j];ev=edge[j];lots=f0.sum()
     w.writerow([r,hz,sw,rule,dist,N[u],len(np.unique(i[j]*2+s[j])),lots,f0@b[j],len(np.unique(h[j])),*(f0@ev),f0@(ev[:,3]>0),f0@(ev[:,3]-ev[:,1])])
  select=(vol>0)&(T<=life[I,0])&(x[I,1]>=bt[0]+1000)
  lookup=defaultdict(lambda:defaultdict(list))
  for idx in np.flatnonzero(select):
   lookup[int(I[idx])][int(S[idx]),int(D[idx])].append((int(H[idx]),int(px[idx]),int(vol[idx]),int(B[idx])))
  for u,dist in enumerate(ds):
   for rule in ['all','plus','shock','shockPlus','pause','recover']:
    g=gates[rule][:,:,u].tolist();led=Ledger();used=set();lots=through=0
    for idx,options in lookup.items():
     todo=[]
     for s in (0,1):
      inv=(1-2*s)*led.q
      d0=0 if inv<0 else u if inv+14<=28 and g[idx][s] else -1
      if d0>=0:
       for h0,p,v0,b0 in options.get((s,d0),[]):todo.append((h0,s,p,v0,b0))
     for j,s,p,v0,b0 in sorted(todo):
      t,side,tradep,q=tr[j].tolist()
      assert j not in used and s==side and 0<v0<=q and x[idx,0]<t<=life[idx,0]
      used.add(j);lots+=v0;through+=v0*b0;led.fill(t*MS,1-s,p,v0,idx)
      l.writerow([r,sw,rule,dist,idx,j,t,s,p,v0,led.q])
    m=led.mark(int(limit)*MS,int(M*2));assert m['peak']<=28 and lots==2*m['completed']+m['open_lots']
    a.writerow([r,sw,rule,dist,lots,through,m['peak'],m['open_lots'],m['exposure'],m['closed'],m['open_mark'],m['marked'],len(led.exits)])
 print(r,flush=True)
for f in files:f.close()

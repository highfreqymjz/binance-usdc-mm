import csv,numpy as np
NAMES='side trigger spread imbalance depth age service momentum flow joint change global'.split()
def writer(name,h):
 f=open(name+'.csv','w');files.append(f);w=csv.writer(f);w.writerow(('depth run H cost model '+h).split());return w
files=[]
acc=writer('accounts','policy single dual keep cancel replace hit gross turnover area lots left cash mark net')
pred=writer('scores','action n nonzero pos realized predicted mseGain selectedGain spells')
states=writer('states','bucket n hit spells G net')
trace=writer('trace','start side review finish gross turnover area lots left cash mark')
def pref(group,t,m,y,valid):
 ix=np.flatnonzero(valid);ix=ix[np.argsort(m[ix])]
 def sums(i,j):
  u=np.searchsorted(m[i],t[j],side='left')
  assert np.all((u==0)|(m[i[np.maximum(0,u-1)]]<t[j])) if len(i) else np.all(u==0)
  L=np.searchsorted(m[i],t[j]-window) if window else 0
  C=np.vstack([np.zeros(y.shape[1]),y[i].cumsum(0)])
  return (u-L)[:,None],C[u]-C[L]
 n,v=sums(ix,slice(None));g=v/np.maximum(n,1)
 yield 'global',g
 for name,x in zip(NAMES,group.T):
  z=np.zeros_like(g)
  for b in np.unique(x):
   j=np.flatnonzero(x==b);u,w=sums(ix[x[ix]==b],j);a=np.sqrt(n[j])
   z[j]=(w+g[j]*a)/np.maximum(1,u+a)
  yield name,z
def run(tag,k):
 z=np.load(f'{tag}{k}.npz');t=z['time'][:,0];X=z['x'];ids=z['ids'];rev=ids[:,2].astype(bool);cl=z['close'];ac=z['acct'];fc=z['fc'];fx=z['fixed'];Y=z['y'];D=z['dual'];assert np.all(t[::2]==t[1::2])
 for h in range(4):
  global window
  window=120*10**9 if h==3 else None
  if h==2:
   m=np.maximum.accumulate(np.maximum(fc,cl.max(1).reshape(-1,2).max(1))).repeat(2)
   y=ac;d=fx;ok=np.ones(len(m),bool)
  else:
   idx=h%3;m=z['time'][:,idx+1];ok=m<2**62
   y=Y[:,idx];d=D[:,idx]
  def val(v):
   return np.stack([v[...,0],v[...,0]-v[...,1]*.00005-v[...,2]*.005],-1)
  new=val(y[:,0]);r=val(y[:,2:])-val(y[:,1:2]);dual=val(d)
  models=zip(pref(X,t,m,new,np.ones_like(ok)),pref(X,t,m,r.reshape(len(t),4),rev),pref(X[::2],t[::2],m[::2],dual,np.ones_like(ok[::2])))
  for (name,p),(_,b),(_,l) in models:
   if name=='global':base=p,b,l
   for j in [0,1]:
    key=[tag,k,[60,180,'flat','rolling'][h],j,name]
    for action,mask,real,hat,g in [('new',ok,new[:,j],p[:,j],base[0][:,j]),('keep-cancel',ok&rev,r[:,0,j],b[:,j],base[1][:,j]),('replace-cancel',ok&rev,r[:,1,j],b[:,2+j],base[1][:,2+j]),('replace-keep',ok&rev,r[:,1,j]-r[:,0,j],b[:,2+j]-b[:,j],base[1][:,2+j]-base[1][:,j]),('both',ok[::2],dual[:,j],l[:,j],base[2][:,j])]:
     sel=mask&(hat>1e-10);v=ids[::2] if action=='both' else ids
     pred.writerow(key+[action,mask.sum(),np.count_nonzero(real[mask]),sel.sum(),real[sel].sum(),hat[sel].sum(),((real[mask]-g[mask])**2-(real[mask]-hat[mask])**2).sum(),real[sel].sum()-real[mask&(g>1e-10)].sum(),len(np.unique(v[sel&(real!=0),1]))])
    if j==0 and name!='global':
     x=X[:,NAMES.index(name)]
     for u in np.unique(x):
      q=ok&(x==u);hit=q&(y[:,0,3]>0)
      states.writerow(key+[u,q.sum(),hit.sum(),len(np.unique(ids[hit,1])),new[q,0].sum(),new[q,1].sum()])
    for policy in ['screen','review','joint','cancel','replace']+(['fixed','bid','ask'] if name=='global' else []):
     scores=p[:,j].reshape(-1,2);best=scores.argmax(1);mx=scores.max(1)
     if policy=='joint':best=np.where(l[:,j]>mx,2,best);mx=np.maximum(mx,l[:,j])
     if policy in ('fixed','bid','ask'):best[:]=dict(fixed=2,bid=0,ask=1)[policy];mx[:]=1
     turn=0;cnt=[0]*6;total=np.zeros(7)
     for i in np.flatnonzero(mx>1e-10):
      if t[2*i]<=turn:continue
      side=best[i];a=0;idx=2*i+side
      if side==2:
       cnt[1]+=1;turn=fc[i];w=fx[i]
      else:
       cnt[0]+=1
       if policy in ('joint','review','cancel','replace') and idx+2<len(t) and rev[idx+2]:
        idx+=2;keep,rep=b[idx,j],b[idx,2+j]
        a=2 if keep>=max(0,rep)-1e-10 else 3 if rep>1e-10 else 1
        if policy=='cancel':a=1
        if policy=='replace':a=3
        cnt[{2:2,1:3,3:4}[a]]+=1
       turn=cl[idx,a];w=ac[idx,a]
      assert turn>t[2*i]
      if w[3]:
       cnt[-1]+=1
       if name in ['joint','global','imbalance','depth','flow','service']:trace.writerow(key+[policy,i,side,a,turn,*w])
      total+=w
     assert abs(total[4])<=14 and abs(total[0]-total[5]-total[6])<1e-6
     acc.writerow(key+[policy,*cnt,*total,val(total)[j]])
for tag in 'mfv':
 for k in range(8,13):run(tag,k);print(tag,k,flush=True)
for f in files:f.close()

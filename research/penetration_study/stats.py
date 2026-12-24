import numpy as np,csv
from pathlib import Path
caps=[14,100,1000,20000000]
names=[f'{a}:{r}' for a in (0,14,100,1000,5000,10000,50000,'half','join') for r in caps[:3]]+[f'{m}:{p}:{c}' for m in ['RT','spread','excess'] for c in caps for p in (['front','join','free'] if m!='excess' else ['join'])]
def write(file,data):
 with open(file,'w') as f:
  w=csv.DictWriter(f,fieldnames=data[0]);w.writeheader();w.writerows(data)
def ratio(x,y):return x/y if y else float('nan')
def score(a,o):
 k=a[:,0];side=a[:,1];sec=a[:,2];spell=a[:,3];D,tie,Y,w=a[:,4:8].T
 rank,r,p,m,j,g,pfull,marg=o.T
 mask=r>0;F=np.clip(D-rank,0,r);ff=F>0;z=F*(Y+w);incl=np.clip(tie-rank,0,r)*(Y+w)
 multiple=(F==r)&mask
 # zero off decisions, paired sides by common block
 ids=(k*10000000+spell).astype(int);_,ix,cnt=np.unique(ids,return_inverse=True,return_counts=True)
 weights=1/cnt[ix]
 def radius(b):
  _,ii=np.unique((k*100000+sec//b),return_inverse=True)
  v=np.bincount(ii,weights=z-z.mean())
  return 1.96*np.linalg.norm(v)/len(z)*np.sqrt(len(v)/(len(v)-1))
 L=(D>=rank+r)&mask
 nz=np.bincount(ix,weights=z);v=np.unique(ids[ff])
 return dict(n=len(r),quote=mask.sum(),hit=ff.sum(),hit_spells=len(v),phat=p.mean(),p=ff.mean(),full=multiple.mean(),fullhat=pfull.mean(),brier=((p-ff)**2).mean(),qtyhat=m.mean(),qty=F.mean(),signed_move=ratio((F*Y).sum(),F.sum()),movehat=ratio(j.sum(),m.sum()),unit=ratio(z.sum(),F.sum()),last=(L*(w+Y)).mean(),lasthat=marg.mean(),gross=z.mean(),forecast=g.mean(),incl=incl.mean(),spell=np.average(z,weights=weights),minus_best=(z.sum()-max(nz))/len(r),rad60=radius(60),rad120=radius(120),rmean=ratio(r.sum(),mask.sum()),rmax=r.max(),mae=np.abs(F-m).mean(),jmse=((F*Y-j)**2).mean(),jzero=((F*Y)**2).mean(),widehits=(ff&(w>.5)).sum(),widegross=(z*(w>.5)).mean(),spreadmax=w[ff].max(initial=0))
def load(k):
 a=np.loadtxt(f'input{k}',dtype=np.int64);a=a[a[:,-1]>0]
 raw=np.memmap(f'raw{k}',dtype='float64',mode='r').reshape(2,len(a),len(names),8)
 b=np.vstack([np.c_[np.full(len(a),k),np.full(len(a),s),(a[:,0]-a[0,0])//10**9,a[:,11],a[:,5+s],a[:,7+s],(1-2*s)*a[:,3]/2,a[:,4]/2,a[:,9+s],a[:,2]] for s in [0,1]])
 return b,raw.reshape(len(b),len(names),8)
def main():
 result=[];runs=[load(k) for k in range(8,13)];a=np.vstack([b for b,v in runs]);np.save('labels.npy',a)
 groups={'both':np.ones(len(a),bool),'bid':a[:,1]==0,'ask':a[:,1]==1}
 for i,name in enumerate(names):
  o=np.vstack([v[:,i,:] for b,v in runs])
  assert np.isfinite(o).all() and (o[:,2]>=0).all() and (o[:,2]<=1+1e-8).all()
  if i>=27:
   assert (o[:,0]<=a[:,8]).all() and (o[:,5]>=0).all()
   if ':join:' in name:assert (o[o[:,1]>0,0]==a[o[:,1]>0,8]).all()
  for group,mask in groups.items():
   for k in [0,8,9,10,11,12]:
    ix=mask if k==0 else mask&(a[:,0]==k)
    result.append(dict(model=name,side=group,run=k,**score(a[ix],o[ix])))
 write('summary.csv',result)
if __name__=='__main__':main()

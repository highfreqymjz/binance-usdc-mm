from score import *
for k in range(8,13):
 raw=np.load(O/f'c{k}.npz');t,m=raw['times'].T;x=raw['a'];y=moment(np.minimum(14,x[:,11:13]),x[:,7]);d=np.load(O/f'front{k}.npz')
 assert np.all(t<m) and np.all(np.diff(t)>0) and np.all(np.diff(m)>=0)
 assert not d['actual'][d['late'],:7].any()
 assert np.all(x[:,11:13]<=x[:,9:11])
 for j in np.linspace(0,len(d['time'])-1,101).astype(int):
  i=np.searchsorted(t,d['time'][j]);seen=m<t[i];parent=y[seen].mean(0)
  assert np.allclose(parent,d['R'][j])
  for key,cond in [('RT',x[:,6]==x[i,6]),('RA',np.floor(np.log2(1+x[:,3]-x[:,2]))==d['age'][j])]:
   ix=seen & cond;w=np.sqrt(seen.sum())
   assert np.allclose(d[key][j],(y[ix].sum(0)+w*parent)/(ix.sum()+w))
 for key in d.files:
  p=d[key]
  if p.ndim!=2:continue
  assert np.isfinite(p).all() and (p[:,:2]>=0).all() and (p[:,:2]<=14+1e-6).all()
  assert (p[:,4:6]*p[:,8:9]+1e-6>=p[:,2:4]**2).all()
 print(k,'ok')

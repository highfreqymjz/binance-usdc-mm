from score import *
# smooth, positive kernel after trigger conditioning. No outcome-driven tuning.
def smooth(x,typ,z,ready):
 out=np.zeros_like(x)
 for g in np.unique(typ):
  ix=np.flatnonzero(typ==g);n=np.searchsorted(ix,ready[ix])
  u=z[ix];v=np.c_[np.ones(len(ix)),x[ix]];local=np.zeros_like(v)
  for j in range(u.shape[1]):
   b=u[:,j:j+1]
   pref=np.vstack([np.zeros(v.shape[1]),(v*b).cumsum(0)])
   local+=b*pref[n]/u.shape[1]
  local+=np.vstack([np.zeros(v.shape[1]),v.cumsum(0)])[n]
  base=np.vstack([np.zeros(v.shape[1]),np.c_[np.ones(len(x)),x].cumsum(0)])[ready[ix]]
  base/=np.maximum(1,base[:,:1])
  local+=np.sqrt(np.maximum(1,ready[ix,None]))*base
  out[ix]=local[:,1:]/np.maximum(1,local[:,:1])
 return out
rows=[]
for k in range(8,13):
 f=np.load(O/f'c{k}.npz');a=f['a'];now,mat=f['times'].T;front=np.load(O/f'front{k}.npz')
 ii=np.searchsorted(now,front['time']);assert (now[ii]==front['time']).all()
 n=np.searchsorted(mat,now);h=a[:,5].astype(int);t=a[:,6];age=np.log1p(a[:,3]-a[:,2]);e=a[:,21:25]
 def norm(u):
  mean=(u.cumsum()-u)/np.maximum(1,np.arange(len(u)))
  return (u-mean)/np.maximum(u+mean,1e-15)
 def skew(u,v):return (u-v)/np.maximum(u+v,1e-15)
 features={'A':norm(age)[:,None],'H':np.c_[2*(h%2)-1,2*(h//2)-1],'K':np.c_[skew(e[:,0],e[:,1]),norm(e[:,:2].sum(1)),skew(e[:,2],e[:,3]),norm(e[:,2:].sum(1))]}
 targets=dict(front=a[:,11:13],display=a[:,11:13]-a[:,15:17],inclusive=a[:,13:15])
 for tag,y in targets.items():
  d=np.load(O/f'{tag}{k}.npz')
  y=moment(np.clip(y,0,14),a[:,7]);assert np.array_equal(y[ii],d['actual'])
  m={s:d[s] for s in ['RT','R','RA','RAH','RAHK']}
  if tag=='front':m.update({s:d[s] for s in ['J0','J1','F','FA']})
  m.update({'soft'+c:smooth(y,t,z,n)[ii] for c,z in features.items()})
  assert np.allclose(smooth(y,t,features['A']*0,n)[ii],m['RT'])
  _,inv,cnt=np.unique(d['spell'],return_inverse=True,return_counts=True)
  for mode,weight in [('cut',np.ones(len(ii))),('spell',1/cnt[inv])]:
   def loss(x):
    diff=x-y[ii]
    return np.average(np.c_[(diff[:,2:4]**2).mean(1),(diff[:,:2]**2).mean(1),(diff[:,:2].sum(1)*d['width']+diff[:,2]-diff[:,3])**2],weights=weight,axis=0)
   for s,v in m.items():
    rows.append([tag,k,mode,s,weight.sum(),*loss(v)])
with open(O/'soft.csv','w') as f:
 w=csv.writer(f);w.writerow(['tag','run','weight','model','n','J','F','G']);w.writerows(rows)
for tag in targets:
 for mode in ['cut','spell']:
  z=defaultdict(list)
  for a,k,b,s,n,*l in rows:
   if tag==a and b==mode:z[s].append(np.array(l)*n)
  for s in z:
   v=np.array(z[s]);base=np.array(z['RT']);print(tag,mode,s,((1-v.sum(0)/base.sum(0))*100).round(4),sum(v[:,0]<base[:,0]))

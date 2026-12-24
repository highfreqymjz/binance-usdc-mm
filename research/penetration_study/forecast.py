from stats import *
def aggregate(k,s):
 x=np.loadtxt('input'+str(k),dtype=np.int64)
 n=np.searchsorted(x[:,1],x[:,0]);t=x[:,2];d=x[:,5+s];y=x[:,3]*(.5-s);w=x[:,4]*.5;v=x[:,-1]>0
 root=np.sqrt(np.maximum(1,n))
 nc=np.vstack([np.zeros(3),(t[:,None]==np.arange(3)).cumsum(0)])[n,t]
 f=v/(root+nc)
 def rev(weight):
  return np.bincount(n,weights=weight,minlength=len(x)+1)[::-1].cumsum()[::-1][1:]
 def prior(b):
  z=rev(f*b/root)
  for j in range(3):z+=rev(f*b*(t==j))*(t==j)
  return z
 mass=prior(1);width=prior(w)
 assert abs(sum(mass)-v.sum())<1e-5
 return np.c_[d,v,v*y,v*(w+y),mass,mass*y,width+mass*y]
def calc(arr,k,s):
 z=np.vstack(arr);d,i=np.unique(z[:,0],return_inverse=True)
 sums=np.array([np.bincount(i,weights=v) for v in z[:,1:].T]).T
 den=sums[:,0].sum();tails=sums[::-1].cumsum(axis=0)[::-1]/den
 assert d[0]==0
 rows=[]
 for a,b,q in zip(d,d[1:],tails[1:]):
  rows.append(dict(run=k,side=s,start=int(a),end=int(b),**dict(zip(['p','j','g','p_hat','j_hat','g_hat'],q))))
 return rows
rows=[];pools={};summary={(r['model'],r['side'],int(r['run'])):r for r in csv.DictReader(open('summary.csv'))}
for k in range(8,13):
 for s in [0,1]:pools[k,s]=aggregate(k,s)
for k in [0,8,9,10,11,12]:
 for s,idx in [('both',[0,1]),('bid',[0]),('ask',[1])]:
  q=calc([pools[l,i] for i in idx for l in (range(8,13) if not k else [k])],k,s);rows+=q
  for a in [0,14,100,1000,5000,10000,50000]:
   for r in [14,100,1000]:
    ref=summary[f'{a}:{r}',s,k]
    for col,key in [('p_hat','qtyhat'),('p','qty'),('g_hat','forecast'),('g','gross')]:
     v=sum(z[col]*max(0,min(a+r,z['end'])-max(a,z['start'])) for z in q)
     assert abs(v-float(ref[key]))<1e-6,(k,s,a,r,v,ref[key])
  if not k:
   print(s,len(q),sum(x['g_hat']>0 for x in q),sum(x['g']>0 for x in q),[(r['start'],r['end'],r['g_hat']) for r in q if r['start']<=0<r['end']])
write('forward_curve.csv',rows)

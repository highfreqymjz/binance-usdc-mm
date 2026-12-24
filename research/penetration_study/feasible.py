from stats import *
a=np.load('labels.npy')
out=[]
for k in [0,8,9,10,11,12]:
 for side in ['both','bid','ask']:
  z=a if not k else a[a[:,0]==k]
  if side!='both':z=z[z[:,1]==(side=='ask')]
  q=z[:,8].astype(int);d=z[:,4].astype(int);p=z[:,6]+z[:,7]
  # size 14, truncate to opportunities where a <= Q. vectors of first differences.
  m=q.max()+2;idx=np.arange(m);available=len(q)-np.searchsorted(np.sort(q),idx,'left')
  def tails(v):
   b=np.minimum(q,v-1)+1
   return (np.bincount(b,weights=p,minlength=m)[::-1].cumsum()[::-1]-np.bincount(b,weights=p,minlength=m)),(np.bincount(b,minlength=m)[::-1].cumsum()[::-1]-np.bincount(b,minlength=m))
  h=np.zeros(m);g=np.zeros(m)
  for j in range(14):
   gj,hj=tails(np.maximum(0,d-j));h+=hj;g+=gj
   if not j:hits=hj
  ok=hits>0;i=np.argmax(np.where(ok,g/np.maximum(1,h),-np.inf))
  out.append(dict(run=k,side=side,positions=ok.sum(),positive=(g>0).sum(),best_position=i,edge=g[i]/h[i],hit=hits[i],eligible=available[i]))
  print(out[-1]) if not k else None
write('feasible.csv',out)

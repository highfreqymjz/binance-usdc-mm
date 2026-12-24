import numpy as np,csv
scores={(r['depth'],int(r['run'])):r for r in csv.DictReader(open('scores.csv')) if (r['cost'],r['H'],r['action'],r['model'])==('1','60','new','joint')}
w=csv.writer(open('checks.csv','w'));w.writerow('depth run rows fullPrefix opened nonzero filtered meanPred meanReal'.split())
for k in range(8,13):
 for tag in 'mfv':
  a=np.load(f'{tag}{k}.npz');t,m=a['time'][:,:2].T;ids=a['ids'];A=a['acct'];C=a['close'];x=a['x'][:,9]
  assert (m>t).all() and (np.diff(t)>=0).all()
  assert (A[:,:,0]==A[:,:,5]+A[:,:,6]).all()
  assert (np.abs(A[:,:,4])<=14).all() and (A[:,:,2]>=0).all()
  assert (C>t[:,None]).all()
  ix=np.where(ids[:,2])[0];assert np.array_equal(A[ix,2],A[ix-2,0]) if tag!='f' else (A[ix,2,3]+abs(A[ix,2,4])>=A[ix,3,3]+abs(A[ix,3,4])).all()
  assert (A[ix,1,3]<=A[ix,2,3]).all()
  Z=a['y'][:,0,0];y=Z[:,0]-.00005*Z[:,1]-.005*Z[:,2]
  inds=np.argsort(m);n=0;s=0;count=np.zeros(36);v=np.zeros(36);out=[]
  for i,u in enumerate(t):
   while n<len(t) and m[inds[n]]<u:
    h=inds[n];s+=y[h];v[x[h]]+=y[h];count[x[h]]+=1;n+=1
   if n and m[i]<2**62:
    p=(v[x[i]]+s/np.sqrt(n))/(count[x[i]]+np.sqrt(n))
    if p>1e-10:out.append((p,y[i]))
  r=scores[tag,k];assert int(r['pos'])==len(out) and np.allclose(np.sum(out,0),[float(r['predicted']),float(r['realized'])])
  cm=np.maximum.accumulate(np.maximum(a['fc'],C.max(1).reshape(-1,2).max(1)))
  w.writerow([tag,k,len(t),(cm<t[-1]).sum(),(Z[:,3]>0).sum(),np.count_nonzero(y),len(out),*(np.mean(out,0) if out else [0,0])])

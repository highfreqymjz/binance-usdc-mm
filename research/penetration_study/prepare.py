from pathlib import Path
import numpy as np
P=Path(__file__).resolve().parent
for k in range(8,13):
 f=np.load(P.parent/f'causal_joint/c{k}.npz');a=f['a'];times=f['times'];z=np.load(P.parent/f'causal_joint/front{k}.npz')
 valid=np.isin(times[:,0],z['time'])
 assert np.array_equal(z['time'],times[valid,0]) and np.all(times[:,0]<times[:,1]) and np.all(np.diff(times[:,1])>=0)
 assert np.array_equal(np.minimum(14,a[valid,11:13]),z['actual'][:,:2])
 assert np.array_equal(a[valid,7],z['actual'][:,7])
 assert np.all(a[:,11:13]<=a[:,13:15])
 y=np.c_[a[:,6],a[:,7:9]*2,a[:,11:17],a[:,-1],valid];assert (y==y.astype('int64')).all()
 np.savetxt(P/f'input{k}',np.column_stack([times,y.astype('int64')]),fmt='%d')

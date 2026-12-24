from stats import *
for k in range(8,13):
 a,v=load(k)
 o=v.reshape(2,-1,len(names),8)
 np.savez_compressed(f'actions{k}',pred=o,models=names,fields=['a','r','p','m','j','g','full','last'])
 assert np.array_equal(np.load(f'actions{k}.npz')['pred'],o)

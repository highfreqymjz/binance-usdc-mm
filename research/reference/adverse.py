import numpy as np,csv,collections
d=collections.defaultdict(list)
for k in [0,1,2,3,5,6,7,8,9,10,11,12,13,14]:
 for delay in (5,20):
  a=np.load(f'r{k}_{delay}.npz')
  for name,x in zip(a['names'],a['scores'].T):
   s=(x<0).astype(int)
   Y=a['Y'][np.arange(len(s)),s];mask=(np.abs(x)>2)&np.isfinite(Y[:,4])
   v=Y[mask,1]*(1-2*s[mask]);n=Y[mask,2];d['dev' if k<=6 else 'late' if k<=9 else 'next',delay,name].append((len(v),sum(v),sum(n>0),sum(v[n>0]),sum(n),n@v,a["post"][np.arange(len(s)),s][mask].sum()))
w=csv.writer(open('adverse.csv','w'));w.writerow('group delay name origins filled lots mean1s meanHit1s meanLot1s gap fromFill1s'.split())
for key,rows in d.items():
 N,V,H,W,F,U,P=np.sum(rows,0);w.writerow([*key,N,H,F,V/N,W/H,U/F,U/F-V/N,P/F])

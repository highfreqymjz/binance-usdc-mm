import csv,numpy as np,collections
out=csv.writer(open('detail.csv','w'));summary=csv.writer(open('summary.csv','w'));ledger=csv.writer(open('ledger.csv','w'))
D=collections.defaultdict(list)
names='opportunities signed250 signed1s fillStarts filledLots T1 per60 net60 posted hits lots absleft area cash mark turnover gross fee05 net wins'.split()
out.writerow(['set','k','delay','source',*names]);summary.writerow(['set','delay','source',*names]);ledger.writerow('k delay source start now unlock lots left gross turnover area'.split())
def agg(a):
 t=a.sum(0);t[1:3]/=t[0];t[5:8]/=max(1,t[4]);t[13:19]*=1e-5
 return t
for k in [0,1,2,3,5,6,7,8,9,10,11,12,13,14]:
 group='dev' if k<=6 else 'late' if k<=9 else 'next'
 for delay in [5,20]:
  z=np.load(f'r{k}_{delay}.npz');Y=z['Y'];T=z['T'];cl=z['close'];scores=z['scores']
  for name,x in zip(z['names'],scores.T):
   side=(x<0).astype(int);sign=1-2*side;j=np.arange(len(x));y=Y[j,side]
   sel=np.abs(x)>2;valid=sel&np.isfinite(y[:,4]);n=y[valid]
   t=[len(n),*(n[:,:2]*sign[valid,None]).sum(0),sum(n[:,2]>0),*n[:,2:5].sum(0),sum(n[:,4]-.00005*n[:,5]-.005*n[:,6])]
   lock=posts=hits=0;A=np.zeros(7)
   for i in np.flatnonzero(sel):
    if T[i,1]<=lock:continue
    posts+=1;lock=cl[i,side[i]];assert lock>T[i,1]
    if not y[i,2]:continue
    hits+=1;A+=y[i,7:];ledger.writerow([k,delay,name,i,T[i,1],lock,*y[i,[11,12,9,10,13]]])
   c,m,g,nom,l,q,a=A;assert c+m==g and abs(q)<=14
   fee=g-.00005*nom;net=fee-.005*a
   raw=np.array(t+[posts,hits,l,abs(q),a,c,m,nom,g,fee,net,int(net>0)])
   D[group,delay,name].append(raw);out.writerow([group,k,delay,name,*agg(raw[None,:])])
for key,v in D.items():summary.writerow([*key,*agg(np.array(v))])

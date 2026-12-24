import numpy as np,csv,collections
D=collections.defaultdict(list)
w=csv.writer(open('online.csv','w'))
header='run delay source target mask n rmse0 rmse gainPct hits lots gross net'.split()
w.writerow(header)
# online ridge, every 1s, all events sharing a decision-second total unit weight.
def walk(x,y,wt,T,mat):
 sec=(T[:,1]-T[0,1])//10**9
 st=np.r_[0,1+np.flatnonzero(np.diff(sec))]
 stop=np.r_[st[1:],len(sec)]
 # only complete decision blocks, prefix matured
 seal=np.maximum.accumulate(np.maximum.reduceat(mat,st))
 R=np.eye(x.shape[1]);b=np.zeros(x.shape[1]);out=np.zeros(len(x));p=0
 for l,r in zip(st,stop):
  while p<len(st) and seal[p]<T[l,1]:
   j=slice(st[p],stop[p]);u=wt[j];v=x[j].T*(u/max(1,u.sum()))
   R+=v@x[j];b+=v@y[j];p+=1
  out[l:r]=x[l:r]@np.linalg.solve(R,b)
 return out
for k in [0,1,2,3,5,6,7,8,9,10,11,12,13,14]:
 for delay in [5,20]:
  z=np.load(f'r{k}_{delay}.npz');T=z['T'];Y=z['Y'];C=z['close'];S=dict(zip(z['names'],z['scores'].T))
  now=T[:,1];j=np.searchsorted(now,now-250000000,side='right')-1;M=z['X'][:,3];dx=M-M[np.maximum(0,j)]
  valid=(now-now[0]>=60e9)&np.isfinite(Y[:,0,4])
  local=np.column_stack([np.ones(len(T)),np.tanh(dx/10),np.tanh(S['moment']/10),np.tanh(S['local']/30)])
  arms={'local':local,'index':np.c_[local,np.tanh(np.nan_to_num(S['index'])/10),np.tanh(np.nan_to_num(S['mark'])/10)]}
  if k<10:
   for lag in [25,100,250]:
    arms[str(lag)]=np.column_stack([local]+[np.tanh(S[n+str(lag)]/10) for n in ['perp','spot','perpMove','spotMove']])
  # seal the 1s target using later target book evidence, not the decision clock
  barrier=np.maximum.accumulate(T[:,4])
  idx=np.searchsorted(barrier,T[:,3]+1000,side='right');m=np.r_[T[:,2],2**62][idx]
  for target in ('move','fill'):
   if target=='move':
    y=Y[:,0,1];wt=np.ones(len(T));mat=m
   else:
    # two orientations, net T1 edge/lots for 14-lot order
    y=np.divide(Y[:,:,3],np.maximum(Y[:,:,2],1)).flatten()
    wt=Y[:,:,2].flatten();mat=np.repeat(T[:,2],2)
   TT=T if target=='move' else np.repeat(T,2,axis=0)
   for name,x in arms.items():
    if target=='fill':x=np.repeat(x,2,axis=0)*np.tile([1,-1],len(x))[:,None];x=np.c_[np.ones(len(x)),x]
    p=walk(x,np.nan_to_num(y),wt,TT,mat)
    if name=='local':base=p
    for mask in (['all','filled'] if target=='move' else ['filled']):
     if target=='move':
      a=Y[:,:,2].sum(1) if mask=='filled' else np.ones(len(T));q=valid
      s=(p<0).astype(int);gate=np.abs(p)>2
     else:
      a=wt;q=np.repeat(valid,2)
      s=p.reshape(-1,2).argmax(1);gate=p.reshape(-1,2).max(1)>0
     v=q&(a>0);l0=np.sum(a[v]*(base[v]-y[v])**2);l=np.sum(a[v]*(p[v]-y[v])**2);n=a[v].sum()
     lock=hits=lots=g=net=0
     for i in np.flatnonzero(gate&(now-now[0]>=60e9)):
      if now[i]<=lock:continue
      lock=C[i,s[i]];row=Y[i,s[i]]
      if row[2]:
       hits+=1;lots+=row[11];g+=row[9];net+=row[9]-.00005*row[10]-.005*row[13]
     key=(delay,name,target,mask)
     r=[n,l0,l,hits,lots,g,net]
     w.writerow([k,*key,n,np.sqrt(l0/n),np.sqrt(l/n),100*(1-l/l0),hits,lots,g*1e-5,net*1e-5])
     D[('early' if k<=6 else 'late' if k<10 else 'next',*key)].append(r)
 print(k,flush=True)
o=csv.writer(open('online_all.csv','w'));o.writerow(header)
for key,rows in D.items():
 n,l0,l,hits,lots,g,net=np.sum(rows,0);o.writerow([*key,n,np.sqrt(l0/n),np.sqrt(l/n),100*(1-l/l0),hits,lots,g*1e-5,net*1e-5])

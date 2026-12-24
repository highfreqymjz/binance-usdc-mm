from pathlib import Path
import numpy as np,csv,collections
from decimal import Decimal
w=csv.writer(open('summary.csv','w'));w.writerow('split tag fee mode lots absleft area gross turnover net positive negative inactive'.split())
f=csv.writer(open('cross.csv','w'));f.writerow('tag run n hit lots jumpPerLot predictedJumpPerLot predictedGrossPerHit actualGrossPerHit'.split())
for split,runs in [('dev',range(8,13)),('test',[13,14])]:
 d=collections.defaultdict(list);e=collections.defaultdict(list)
 for x in csv.DictReader(open(split+'ledger.csv')):e[int(x['run']),x['tag'],x['fee'],x['mode']].append(x)
 accounts=list(csv.DictReader(open(split+'accounts.csv')))
 for k in runs:
  tape=[]
  for line in open(f'../core{k}/wire10.tsv'):
   _,_,t,kind,_,_,_,_,m,p,_,n=line.split()
   if kind=='aggTrade':tape.append((int(t),1-int(m),int(Decimal(p)*100),int(Decimal(n)*1000)))
  for tag in 'mv':
   z=np.load(f'{tag}{k}.npz');a=z['rows'];end,M=z['end'];ix=z['ix'];y=z['y'];D=z['diag'].reshape(-1,2,4)
   if k<13:
    prev=np.load(f'../lifecycle/{tag}{k}.npz')
    assert np.allclose(y[:,[0,1],2],prev['y'][np.stack([2*ix,2*ix+1],1),0,0,:3])
    assert np.allclose(y[:,4,2],prev['dual'][ix,0,:3])
    for j in [0,1]:
     assert np.allclose(y[:,6+j*2:8+j*2,2],prev['y'][2*ix+j,0,2:4,:3]-prev['y'][2*ix+j,0,1:2,:3])
   # Independent causal ratio of weighted first jump / executed lots and lifecycle value / positive fill
   now,_,m,sp,g=a[:,:5].T
   starts=np.r_[0,np.flatnonzero(np.diff(sp))+1];length=np.diff(np.r_[starts,len(sp)])
   block=np.repeat((now[starts]-now[0])//60000000000,length)
   u=np.repeat(1/length,length);G=np.zeros((len(a),2));G[ix]=y[:,0:2,2,0]
   stats=np.stack([D[:,:,2],D[:,:,3],D[:,:,2]>0,G],-1);hist=np.zeros((9,2,4));N=np.zeros(9);out=np.zeros_like(stats)
   groups=[np.where(block==b)[0] for b in np.unique(block)];p=0
   for i,t in enumerate(now):
    while p<len(groups) and m[groups[p]].max()<t:
     j=groups[p];np.add.at(hist,g[j],stats[j]*u[j,None,None]);np.add.at(N,g[j],u[j]);p+=1
    out[i]=hist[g[i]]+hist.sum(0)/np.sqrt(max(N.sum(),1))
   ok=(m<2**62)[:,None]&(out[:,:,2]>0)
   h=stats[ok].sum(0);ph=out[ok];v=stats[ok]
   f.writerow([tag,k,len(v),h[2],h[0],h[1]/h[0],sum(v[:,0]*ph[:,1]/ph[:,0])/h[0],sum(v[:,2]*ph[:,3]/ph[:,2])/h[2],h[3]/h[2]])
   for x in accounts:
    if x['run']!=str(k) or x['tag']!=tag:continue
    fee=x['fee'];mode=x['mode'];used=set();q=last=cash=area=nom=lots=0
    for r in e[k,tag,fee,mode]:
     t,j,n,p,s=map(int,[r[l] for l in ('t','trade','f','p','side')])
     assert j not in used and last<=t<=end and tape[j][:3]==(t,s,p) and tape[j][3]>=n
     used.add(j);area+=(t-last)*q*q;last=t;q+=n*(1-2*s);cash-=n*p*(1-2*s);nom+=n*p;lots+=n
     assert abs(q)<=28 and q==int(r['q'])
    A=(area+(end-last)*q*q)/1000;G=(cash+q*M)*1e-5;val=G-int(fee)*(.00005*nom+.005*A)*1e-5
    assert np.allclose([G,A,val,lots,q],[float(x[j]) for j in ['gross','area','net','lots','left']])
    d[tag,fee,mode].append([lots,abs(q),A,G,nom*1e-5,val,val>0,val<0,lots==0])
 for key,v in d.items():w.writerow([split,*key,*np.round(np.sum(v,0),8)])

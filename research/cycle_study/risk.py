from report import *
policies=['T1','T2','T3','floor']
front=[];validation=[];gaps=[];rec=[]
def stable(k):
 data=defaultdict(dict)
 for x in csv.DictReader(open(P/f'cycles{k}.csv')):
  if x['design']=='join':
   r={key:parse(v) for key,v in x.items()};data[r['horizon'],r['policy']][r['id']]=r
 ks=list(data['60s','T1'])
 for fee in [0,.5]:
  for risk in [0,.01,.05]:
   for typ in ['all','direction']:
    counts=Counter();values=defaultdict(lambda:np.zeros(4));past=0
    for j in ks:
     R=[data['60s',p][j] for p in policies];a=R[0]
     def rate(x):return 0 if typ=='all' else int(np.sign(x['q']))
     def obj(x):return total(x)-fee*1e-4*(x['entrynom']+abs(x['cash']))-risk*.5*(x['area0']+x['area1'])
     while past<len(ks):
      z=ks[past];r=data['60s','T1'][z]
      if r['seal60']>=a['mat']:break
      assert r['cover60'] and z<j
      if r['q']:
       counts[rate(r)]+=lots(r)
       values[rate(r)]+=np.array([obj(data['60s',p][z]) for p in policies])
      past+=1
     n=counts[rate(a)]
     choice=np.argmax(values[rate(a)]) if n else 1
     # horizon coverage is used only after selection
     if a['cover60']:
      rec.append([k,fee,risk,typ,lots(a),obj(R[choice]),obj(R[1]),total(R[choice]),int(choice)])
 for p in policies:
  h=[r for r in data['60s',p].values() if r['cover60']]
  e=[r for r in data['end',p].values()]
  for x in h+e:
   assert x['bid']-x['ask']==x['q'] and x['area1']>=x['fineleft'] and (x['left']==0)==(x['closed']!=INF)
   assert total(x)==sum(x[c] for c in ['width','jump','second','drift','spread','residual'])
   assert x['left']<=abs(x['q'])
  cut=sum(total(x) for x in h);q=sum(lots(x) for x in h)
  gaps.append(dict(run=k,policy=p,lots=q,gross=cut,area=sum(r['area0']+r['area1'] for r in h),notional=sum(r['entrynom']+abs(r['cash']) for r in h)))
 t1,t2=(data['end',p] for p in policies[:2])
 print(k,'different realized T1/T2',sum(total(x)!=total(t2[i]) for i,x in t1.items()))
for k in range(8,13):stable(k)
for k in [0,8,9,10,11,12]:
 for fee in [0,.5]:
  for risk in [0,.01,.05]:
   for typ in ['all','direction']:
    u=np.array([x[4:] for x in rec if x[1:4]==[fee,risk,typ] and (not k or x[0]==k)])
    v=u.sum(0);validation.append(dict(run=k,fee=fee,kappa=risk,group=typ,net=v[1]/v[0],T2_net=v[2]/v[0],gross=v[3]/v[0],**dict(zip(policies,np.bincount(u[:,-1].astype(int),minlength=4)))))
  W=[]
  for p in policies:
   L=[x for x in gaps if (not k or x['run']==k) and x['policy']==p]
   def sm(c):return sum(x[c] for x in L)
   W.append(((sm('gross')-fee*1e-4*sm('notional'))/sm('lots'),.5*sm('area')/sm('lots')))
  for i,(b,c) in enumerate(W):
   lo=0;hi=math.inf
   for j,(v,d) in enumerate(W):
    if c>d:hi=min(hi,(b-v)/(c-d))
    elif c<d:lo=max(lo,(b-v)/(c-d))
    elif v>b:hi=-1
   front.append(dict(run=k,fee=fee,policy=policies[i],intercept=b,slope=-c,optimal=lo<=hi,low=lo if lo<=hi else None,high=hi if lo<=hi else None))
write('risk_forward.csv',validation);write('envelope.csv',front)

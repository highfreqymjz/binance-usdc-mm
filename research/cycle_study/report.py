from cycle import *
from collections import defaultdict,Counter
def write(name,rows):
 with open(P/name,'w') as f:
  wr=csv.DictWriter(f,fieldnames=list(rows[0]));wr.writeheader();wr.writerows(rows)
def parse(v):
 try:return int(v)
 except:
  try:return float(v)
  except:return v
def total(r):return r['entrycash']+r['cash']+r['mark']
def lots(r):return r['bid']+r['ask']
def summary(a):
 def sm(k):return sum(x[k] for x in a)
 q=sum(map(lots,a));p=sum(map(total,a));n=len(a)
 if not n:return dict(n=0)
 cashout=sm('cash');nom=sum(x['entrynom']+abs(x['cash']) for x in a)
 area=sm('area0')+sm('area1')
 comp=[x for x in a if x['left']==0];rem=[x for x in a if x['left']];positive=sum(total(x)>0 for x in a)
 times=[(x['elapsed']+x['initms'])*.001 for x in a]
 z=defaultdict(list);block=defaultdict(float)
 for x in a:
  z[x['run'],x['spell']].append(total(x)/lots(x))
  block[x['run'],x['now']//60000000000]+=total(x)-lots(x)*p/q
 return dict(n=n,spells=len(z),lots=q,matched=sum(min(x['bid'],x['ask'])*2 for x in a),flat=sum(x['q']==0 for x in a),completed=len(comp),censored=len(rem),residual_lots=sm('left'),win=positive/n,**{k:sm(k)/q for k in 'width jump initial second drift spread residual'.split()},gross=p/q,complete_unit=sum(map(total,comp))/sum(map(lots,comp)) if comp else None,unclosed_pnl=sum(map(total,rem))/q,median=np.median(times),p90=np.quantile(times,.9),area=area/q,fine_area=(sm('area0')+sm('fineleft'))/q,per_spell=np.mean([np.mean(v) for v in z.values()]),block_radius=1.96*math.sqrt(sum(v*v for v in block.values()))/q,fee_bps_zero=1e4*p/nom,cost_halfbp=(p-nom*5e-5)/q,kappa_zero=2*p/area if area else None,net_usdc=p*1e-5,peak=max(abs(x['q']) for x in a),exited=sum(abs(x['q'])-x['left'] for x in a),notional=nom*1e-5)
def report():
 alls=defaultdict(list);ledger=[];sel=[];audit=[]
 policies=['T1','T2','T3','floor']
 for k in range(8,13):
  data=defaultdict(dict)
  for x in csv.DictReader(open(P/f'cycles{k}.csv')):
   r={key:parse(v) for key,v in x.items()};data[r['design'],r['horizon'],r['policy']][r['id']]=r
  orig=np.loadtxt(P/f'origins{k}',dtype='int64')
  # select exit at entry label confirmation. Uniformly aged targets, never score early completion first
  for group in ['all','direction']:
   hist=defaultdict(lambda:np.zeros(4));counts=Counter();i=0
   for idx,r in data['join','60s','T1'].items():
    def key(x):return int(np.sign(x['q'])) if group=='direction' else 0
    while i<len(orig) and orig[i,4]<r['mat']:
     h=orig[i,0];i+=1;old=data['join','60s','T1'].get(h)
     if old and old['q']!=0:
      assert old['seal60']<r['mat']
      val=np.array([total(data['join','60s',p][h]) for p in policies])
      hist[key(old)]+=val;counts[key(old)]+=lots(old)
    v=hist[key(r)];n=counts[key(r)];p=policies[int(np.argmax(v))] if n else 'T2'
    a=data['join','60s',p][idx]
    if not r['cover60']:continue
    sel.append(dict(run=k,id=idx,group=group,mat=r['mat'],history=n,choice=p,realized=total(a)/lots(a),**dict(zip(policies,v/max(1,n)))))
    alls['h60','join',group].append(a)
    if idx in data['join','end',p]:alls['chosen_end_matched','join',group].append(data['join','end',p][idx])
  for (design,horizon,pol),D in list(data.items()):
   if horizon=='60s':
    alls['h60','join',pol].extend(r for r in D.values() if r['cover60'])
    continue
   alls['end',design,pol].extend(D.values())
   if design=='join':
    alls['chosen_end_matched',design,pol].extend(r for r in D.values() if r['cover60'])
    for sg in [-1,0,1]:
     alls['side'+str(sg),design,pol].extend(r for r in D.values() if np.sign(r['q'])==sg)
   free=-1;num=0;cash=0;worst=0;peak=0;selrows=[]
   for idx,now,mat,t1,s60,spell,kind in orig:
    if now<=free:continue
    num+=1;free=mat
    if idx not in D:continue
    r=D[idx];free=r['closed'];selrows.append(r);cash+=total(r)*1e-5;peak=max(cash,peak);worst=min(worst,cash-peak)
    ledger.append(dict(run=k,design=design,policy=pol,id=idx,now=now,free=free,pnl=total(r)*1e-5,wealth=cash,left=r['left']))
   alls['serial',design,pol].extend(selrows)
   audit.append(dict(run=k,design=design,policy=pol,attempts=num,hits=len(selrows),final=cash,drawdown_cycle=worst))
 results=[]
 for (sample,design,policy),L in alls.items():
  for k in [0,8,9,10,11,12]:
   q=summary([x for x in L if not k or k==x['run']])
   if q['n']:results.append(dict(sample=sample,design=design,policy=policy,run=k,**q))
 write('summary.csv',results);write('serial.csv',ledger);write('serial_audit.csv',audit);write('choices.csv',sel)
if __name__=='__main__':report()

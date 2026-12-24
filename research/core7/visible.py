"""Own-price stopping times. Labels constructed after collection. No orders."""
import sys,bisect,statistics,json,itertools
from pathlib import Path
from decimal import Decimal
sys.path.insert(0,'../binance-usdc-mm/verification')
from matching import calibration,MS
lo,hi=calibration(Path('.'))
print('offset_ms',lo/MS,hi/MS)
book=[];prints=[[],[]];last=None
for raw,stage in zip(open('timed.tsv'),itertools.islice(open('data10/stages.tsv'),2,None),strict=True):
 d=json.loads(raw.split('\t',2)[2])['data']
 now=int(stage.split()[4]);k=d['e']
 if k=='bookTicker':
  book.append((d['T']*MS,now,*(int(Decimal(d[key])*unit) for key,unit in zip('baBA',[100,100,1000,1000]))))
 if k=='aggTrade':
  if last is not None:assert d['a']==last+1
  last=d['a']
  assert 0<=Decimal(d['nq'])<=Decimal(d['q'])
  prints[int(not d['m'])].append((d['T']*MS,now,int(Decimal(d['p'])*100),int(Decimal(d['nq'])*1000)))
assert all(x[0]<=y[0] for x,y in zip(book,book[1:]))
end=max(x[-1][0] for x in prints)
spells=[[],[]]
for s in (0,1):
 tape=prints[s]
 assert tape==sorted(tape)
 side=1-2*s;r=[]
 for _,it in itertools.groupby(enumerate(book),key=lambda x:x[1][2+s]):
  g=list(it);j=g[-1][0]+1
  if j==len(book) or book[j][0]>=end:break
  _,origin=g[0];start,seen=origin[:2];stop=book[j][0];price=origin[2+s];queue=origin[4+s]
  cut=next((x[0] for _,x in g if x[3-s]!=origin[3-s]),stop)
  v=tape[bisect.bisect_left(tape,(start+MS,)):bisect.bisect_left(tape,(stop,))]
  v=[x for x in v if x[2]==price]
  hidden=sum(n for t,w,p,n in v if t+MS<=seen+lo and w>seen)
  strict=sum(n for t,w,p,n in v if t>seen+hi)
  early=sum(n for t,w,p,n in v if t>seen+hi and t<cut)
  native=sum(n for t,w,p,n in v)
  half=(origin[3]-origin[2])/2
  change=side*(sum(book[j][2:4])-sum(origin[2:4]))/2
  spells[s].append((start,stop,price,max(0,strict-queue)))
  r.append(dict(native=native>queue,strict=strict>queue,early=early>queue,increment=strict>queue>=early,
    lost=native>queue>=strict,hidden=hidden>0,stale=stop<=seen+hi,peer=cut<stop,touch=strict>0,
    width=half,move=change,net=half+change,excess=max(0,strict-queue)))
 print('bid' if not s else 'ask',len(r))
 for key in ['all','native','strict','early','increment','lost','hidden','stale','peer','touch']:
  rows=[x for x in r if key=='all' or x[key]]
  print(key,len(rows),*[round(statistics.mean(x[k] for x in rows),5) if rows else None for k in ('width','move','net','excess')],sum(x['net']<0 for x in rows))
# Count the cumulative opposite-side *public excess* after the source
# generation. Each count is conditional on one event, not additive P&L.
for s in (0,1):
 opposite=spells[1-s]
 marks=[r[0] for r in opposite]
 results=[]
 for a,b,px,target in spells[s]:
  if target<=0:continue
  idx=bisect.bisect_left(marks,b+MS)
  if idx==len(opposite):continue
  left=target;cash=0;gens=0
  for j in range(idx,len(opposite)):
   _,stop,price,amount=opposite[j]
   served=min(amount,left)
   if served:gens+=1
   cash+=served*(price-px)*(1-2*s)
   left-=served
   if not left:break
  results.append((left==0,(stop-b)/MS,gens,cash/target if not left else None,1-left/target))
 if results:
  full=[x for x in results if x[0]]
  print('reverse',s,len(results),len(full),'covered volume mean',statistics.mean(x[4] for x in results))
  if full:print('completed-only median ms',statistics.median(x[1] for x in full),'multigen',sum(x[2]>1 for x in full),'mean paired ticks',statistics.mean(x[3] for x in full))

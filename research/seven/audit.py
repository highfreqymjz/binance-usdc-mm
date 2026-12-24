import json,collections,itertools,bisect,statistics
from decimal import Decimal
def describe(key,a):
 a=sorted(a)
 if a:print(key,len(a),*[round(a[int(p*(len(a)-1))],5) for p in (.5,.95,.99,1)])
snap,bridge=map(json.loads,open('bridge'));u=bridge['data']['u']
assert bridge['data']['U']<=snap['lastUpdateId']<=u
bids,asks=[{int(Decimal(p)*100):q for p,q in snap[k]} for k in ('bids','asks')]
def update(d):
 for row,key in [(bids,'b'),(asks,'a')]:
  for p,q in d[key]:
   p=int(Decimal(p)*100)
   if Decimal(q):row[p]=q
   else:row.pop(p,None)
update(bridge['data'])
a=collections.defaultdict(list);groups=collections.Counter();book=[];tr=[[],[]];bad=0
stage=[list(map(int,l.split())) for l in open('data/stages.tsv')][2:]
vis=[list(map(int,l.split())) for l in open('data/visibility.tsv')][2:]
for raw,z,x in itertools.zip_longest(open('timed.tsv'),stage,vis):
 m,w,l=raw.split('\t',2);w=int(w);d=json.loads(l)['data'];k=d['e'];groups[k]+=1
 assert d['s']=='ETHUSDC'
 a[k+' delivery_ms'].append(w/1e6-d['E'])
 if 'T' in d and k!='markPriceUpdate':a[k+' publish_ms'].append(d['E']-d['T'])
 if k=='depthUpdate':
  assert d['pu']==u
  u=d['u'];update(d)
  bad+=z[5:8]!=[u,max(bids),min(asks)]
 if k=='bookTicker':
  groups['ahead']+=d['u']>u
  book.append((d['T'],int(Decimal(d['b'])*100),int(Decimal(d['a'])*100),int(Decimal(d['B'])*1000),int(Decimal(d['A'])*1000)))
 if k=='aggTrade' and 'nq' in d:
  tr[int(not d['m'])].append((d['T'],int(Decimal(d['p'])*100),int(Decimal(d['nq'])*1000)))
 for key,v in zip(['pipe','clock','decode','apply','commit','post','total'],[x[0]-w,z[0]-x[0],z[1]-z[0],z[2]-z[1],z[3]-z[2],z[4]-z[3],z[4]-w]):a[key].append(v/1e6)
 groups['depth_ok']+=z[-1]
print(groups,'bad',bad,'n',len(stage)); 
for k,v in a.items():describe(k,v)
# Ex-post identifiable strict public volume, censor at the last trade watermark.
print('ordinary counts',list(map(len,tr)))
if not all(tr):quit()
for side in range(2):
 assert all(b[0]>=a[0] for a,b in zip(book,book[1:]))
 assert tr[side]==sorted(tr[side],key=lambda x:x[0])
 end=max(r[-1][0] for r in tr)
 b=[list(g)[-1] for _,g in itertools.groupby(book,lambda r:r[0]) if _<end]
 t=tr[side];sign=1-2*side;obs=[]
 for _,g in itertools.groupby(b,lambda x:x[1+side]):
  g=list(g);i=bisect.bisect_right(b,(g[-1][0]+1,))
  if i==len(b):continue
  r=g[0];start=r[0];px=r[1+side];stop=b[i][0];ahead=r[3+side]
  j=bisect.bisect_right(t,(start+1,));h=bisect.bisect_left(t,(stop,))
  vol=sum(v for _,p,v in t[j:h] if p==px)
  cut=next((x[0] for x in g if x[2-side]!=r[2-side]),stop)
  early=sum(v for stamp,p,v in t[j:h] if stamp<cut and p==px)
  edge=sign*((b[i][1]+b[i][2])/2-px)
  obs.append((stop-start,cut<stop,vol>ahead,early>ahead,edge,min(vol,ahead)))
 print('side',side,'stays/peer/through/early',len(obs),*[sum(x[k] for x in obs) for k in (1,2,3)])
 describe('duration_ms',[x[0] for x in obs])
 for k in (2,3):
  ls=[x[4] for x in obs if x[k]]
  print('crossed',k,'mean terminal ticks',statistics.mean(ls) if ls else None,'negative',sum(x<0 for x in ls))

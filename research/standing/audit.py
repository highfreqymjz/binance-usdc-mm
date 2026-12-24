import csv,sys
from pathlib import Path
from decimal import Decimal
from bisect import bisect_right
w=csv.writer(open('audit.csv','w'));w.writerow('run cap arm buy sell mark gross crossMark spread drift area'.split())
for k in range(8,13):
 t=[];b=[];a=[];tr=[]
 for l in open(Path(__file__).resolve().parent.parent/f'core{k}/wire10.tsv'):
  _,_,ms,kind,bid,ask,_,_,m,p,_,n=l.split()
  if kind=='bookTicker':
   t.append(int(ms));b.append(int(Decimal(bid)*100));a.append(int(Decimal(ask)*100))
  if kind=='aggTrade':tr.append((int(ms),int(Decimal(p)*100),1-int(m),int(Decimal(n)*1000)))
 end=min(t[-1],tr[-1][0])-1;i=bisect_right(t,end)-1
 fills=list(csv.DictReader(open(f'fills{k}.csv')))
 for x in csv.DictReader(open(f'account{k}.csv')):
  q=buy=sell=spread=area=last=0;used=set()
  for v in fills:
   if any(v[f]!=x[f] for f in ('arm','cap')):continue
   ms,j,n,p,s=[int(v[f]) for f in ('ms','trade','lots','price','side')]
   assert j not in used and tr[j][:3]==(ms,p,s) and n<=tr[j][-1] and last<=ms<=end
   used.add(j);area+=(ms-last)*q*q;last=ms
   if s:sell+=p*n;q-=n
   else:buy+=p*n;q+=n
   h=bisect_right(t,ms)-1;spread+=(1-2*s)*n*((a[h]+b[h])/2-p)
   assert abs(q)<=int(x['cap'])
  area+=q*q*(end-last);g=sell-buy+q*(b[i]+a[i])/2
  assert [sell-buy,q,g,area/1000,sell+buy]==[float(x[f]) for f in ('cash','left','gross','area','nom')]
  w.writerow([k,x['cap'],x['arm'],buy,sell,g-sell+buy,g,sell-buy+q*(b[i] if q>0 else a[i]),spread,g-spread,area/1000])

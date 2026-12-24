import csv,numpy as np
def read(prefix):
 return [{k:0 if v=='end' else float(v) if k!='arm' else v for k,v in row.items()} for i in range(8,13) for row in csv.DictReader(open(f'{prefix}{i}.csv'))]
m=read('match');a=read('account')
def total(d,k):return sum(x[k] for x in d)
def row(d):
 g=total(d,'gross');n=total(d,'nom');r=total(d,'area')
 return [round(t,7) for t in [total(d,'cash')*1e-5,total(d,'mark')*1e-5,g*1e-5,n*1e-5,r,(g-.00005*n)*1e-5,(g-.005*r)*1e-5]]
w=csv.writer(open('pairs.csv','w'));w.writerow('run H subset arm N spells early old changed faster slower flat remain RMST cash mark G turnover A fee05 risk01'.split())
for k in [0,8,9,10,11,12]:
 for h in [60,0]:
  for group in ['all','eligible','live']:
   z=[x for x in m if (not k or x['run']==k) and x['horizon']==h and x['entryq'] and (group=='all' or x[group])]
   for arm in ['reset','keep','refresh']:
    d=[x for x in z if x['arm']==arm];base=[x for x in z if x['arm']==('keep' if arm=='refresh' else 'reset')]
    if not d:continue
    diff=[x['seconds']-y['seconds'] for x,y in zip(d,base)]
    out=[k,h,group,arm,len(d),len(set((x['run'],x['spell']) for x in d)),total(d,'early'),total(d,'old'),sum(any(x[f]!=y[f] for f in ['gross','area','seconds']) for x,y in zip(d,base)),sum(t<0 for t in diff),sum(t>0 for t in diff),sum(not x['left'] for x in d),sum(abs(x['left']) for x in d),round(np.mean([x['seconds'] for x in d]),5),*row(d)]
    w.writerow(out)
    if not k and (group=='all' or h==0):print(*out)
w=csv.writer(open('accounts.csv','w'));w.writerow('run cap arm sec posts cancels lots absleft exposure closed meanClosed cash mark G turnover A fee05 risk01'.split())
for cap in [14,28,56]:
 for arm in ['common','keep','atomic','cancel','fast','wait']:
  for k in [0,8,9,10,11,12]:
   d=[x for x in a if x['cap']==cap and x['arm']==arm and (not k or x['run']==k)]
   out=[k,cap,arm,*[round(total(d,f),4) for f in ['seconds','posts','cancels','qty']],sum(abs(x['left']) for x in d),round(total(d,'exposed'),3),total(d,'closed'),round(total(d,'closedsec')/max(1,total(d,'closed')),3),*row(d)]
   w.writerow(out)
   if not k:print(*out,[x['gross'] for x in d])
e=read('early')
w2=csv.writer(open('first.csv','w'));w2.writerow('run H arm N spells alive changed faster slower flat RMST meanArea tickPerLot'.split())
for k in [0,8,9,10,11,12]:
 for h in ['60','end']:
  def group(arm):return [x for x in e if x['arm']==arm+h and (not k or x['run']==k)]
  for arm in ['keep','atomic','cancel','bound']:
   d=group(arm);n=len(d);base=group('keep')
   assert [(x['run'],x['id']) for x in d]==[(x['run'],x['id']) for x in base]
   out=[k,h,arm,n,len(set((x['run'],x['spell']) for x in d)),total(d,'alive'),sum(any(x[f]!=y[f] for f in ['gross','area','seconds']) for x,y in zip(d,base)),sum(x['seconds']<y['seconds'] for x,y in zip(d,base)),sum(x['seconds']>y['seconds'] for x,y in zip(d,base)),sum(not x['left'] for x in d),total(d,'seconds')/n,total(d,'area')/n,total(d,'gross')/n/14]
   w2.writerow(out)
   if not k:print(*out)

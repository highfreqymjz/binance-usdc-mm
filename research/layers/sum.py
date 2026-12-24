import csv,collections,numpy as np
for f,n in [('stats',5),('accounts',4)]:
 d=collections.defaultdict(list)
 rd=csv.reader(open(f+'.csv'));h=next(rd);w=csv.writer(open(f+'_all.csv','w'))
 w.writerow(['set']+h[1:]+(['pct','positiveRuns','withoutBest'] if n==5 else ['wins','withoutBest','unit']))
 for row in rd:
  for label in ['all','last' if row[0] in ['core13','core14'] else 'early']:
   d[(label,*row[1:n])].append(list(map(float,row[n:])))
 for k,v in d.items():
  a=np.array(v);s=a.sum(0)
  if n==5:
   s[5:]/=s[2] if s[2] else np.nan;ext=[100*s[1]/max(1,s[0]),sum(a[:,8]>0),(sum(a[:,8])-max(a[:,8]))/max(1,s[2]-a[a[:,8].argmax(),2])]
  else:
   s[2]=a[:,2].max();ext=[sum(a[:,7]>0),s[7]-max(a[:,7]),1e5*s[7]/max(1,s[0])]
  w.writerow([*k,*np.round([*s,*ext],6)])

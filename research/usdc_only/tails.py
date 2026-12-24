import csv,numpy as np,collections
g=collections.defaultdict(list)
for r in csv.DictReader(open('mark.csv')):
 if r['m5000']=='' or r['mode']!='base':continue
 for field in ['now','m10','m100','m1000']:
  for s in ('pool',r['run']):
   g[s,r['clock'],r['sweep'],r['late'],field].append((float(r[field]),int(r['size'])))
w=csv.writer(open('tails.csv','w'));w.writerow('run clock sweep late horizon n mean posRate lossRate avgPositive avgLoss p10 median p90 trim1 trim5 trim10'.split())
for key,v in g.items():
 x=np.repeat(*[np.array(a) for a in zip(*v)]);x.sort()
 w.writerow([*key,len(x),*np.round([x.mean(),np.mean(x>0),np.mean(x<0),x[x>0].mean() if max(x)>0 else 0,x[x<0].mean() if min(x)<0 else 0,*np.percentile(x,[10,50,90]),*[x[int(len(x)*t):].mean() for t in [.01,.05,.1]]],6)])

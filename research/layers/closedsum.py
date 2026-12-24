import csv,numpy as np,collections
d=collections.defaultdict(lambda:collections.defaultdict(list))
for r in csv.DictReader(open('closed_exit.csv')):
 for category in [r['d']]+(['3-10'] if int(r['d'])<=10 else []):
  if category=='3-10' and r['kind']=='serial':continue
  d[r['sweep'],r['rule'],category,r['wait'],r['exitDist'],r['kind']][r['run']].append([float(r[k]) for k in ['lots','closed','left','held','area','gross']])
w=csv.writer(open('closed_exit_all.csv','w'));w.writerow('sweep rule d wait exitDist kind N lots closed left avgTime A grossUSDC perLot wins active withoutBest'.split())
for k,v in d.items():
 a=np.array([np.sum(xs,0) for xs in v.values()]);n=sum(map(len,v.values()));l,c,r,t,A,g=a.sum(0)
 w.writerow([*k,n,l,c,r,*np.round([t/n,A,g*1e-5,g/l,sum(a[:,-1]>0),len(v),(g-max(a[:,-1]))*1e-5],6)])

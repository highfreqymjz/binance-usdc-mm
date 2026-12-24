import numpy as np,collections,csv
def read(p):
 for r in csv.DictReader(open(p+'.csv')):yield r
w=csv.writer(open('decay.csv','w'));keys='pre now m10 m50 m100 m250 m500 m1000 m5000'.split()
w.writerow(['sample','clock','sweep','late','mode','fills','lots',*keys])
d=collections.defaultdict(list)
for x in read('mark'):
 if x['m5000']=='':continue
 v=[float(x[k]) for k in ['size']+keys]
 for g in ('all',('held' if x['run'] in ['core13','core14'] else 'other')):
  d[g,x['clock'],x['sweep'],x['late'],x['mode']].append(v)
for key,v in d.items():
 a=np.array(v);w.writerow([*key,len(a),sum(a[:,0]),*np.round(np.average(a[:,1:],axis=0,weights=a[:,0]),5)])
w=csv.writer(open('comparison.csv','w'));w.writerow('clock delay sweep late mode lots closed open total perlot wins'.split())
d=collections.defaultdict(list)
for p in ('detail','instant'):
 for x in read(p):
  if p=='instant' and x['clock']=='0':continue
  d[x['clock'],x['delay'],x['sweep'],x['late'],x['mode']].append([float(x[k]) for k in ['lots','closed','open','total']])
for key,v in d.items():
 assert len(v)==14
 a=np.array(v);t=a.sum(0)
 w.writerow([*key,*np.round(t,7),round(t[-1]*1e5/t[0],6),sum(a[:,-1]>0)])

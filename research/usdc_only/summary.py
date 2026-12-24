import csv,collections,numpy as np
a=list(csv.DictReader(open('detail.csv')));assert len(a)==980
out=csv.writer(open('summary.csv','w'));cols=list(a[0])[6:]
out.writerow(['set','clock','delay','sweep','late','mode',*cols,'wins','minusBest','oneSecond','unit'])
for group,runs in [('all',None),('later',['core13','core14']),('dev',['seven','second','native','core3','core5','core6','core7','core8','core9','core10','core11','core12'])]:
 d=collections.defaultdict(list)
 for x in a:
  if runs and x['run'] not in runs:continue
  d[tuple(list(x.values())[1:6])].append([float(x[c]) for c in cols])
 for key,v in d.items():
  arr=np.array(v);t=arr.sum(0);t[6]=arr[:,6].max()
  assert abs(t[9]+t[10]-t[11])<1e-7
  out.writerow([group,*key,*np.round(t,7),sum(arr[:,11]>0),round(t[11]-arr[:,11].max(),7),round(t[14]/max(1,t[15]),5),round(t[11]*1e5/max(1,t[4]),5)])

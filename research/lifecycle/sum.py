import csv,collections,numpy as np
for f,bucket in [('accounts','policy'),('scores','action'),('states','bucket')]:
 rows=collections.defaultdict(list)
 for x in csv.DictReader(open(f+'.csv')):
  rows[tuple(x[t] for t in ['depth','H','cost','model',bucket])].append(x)
 o=csv.writer(open(f+'_all.csv','w'))
 for j,(key,d) in enumerate(rows.items()):
  if len(d)!=5:
   assert f=="states"
   d=[next((v for v in d if int(v["run"])==i),dict.fromkeys(x,0)) for i in range(8,13)]
  cols=list(x)[6:];vals=np.array([[float(v[c]) for c in cols] for v in d])
  if f=='accounts':
   vals[:,10]=abs(vals[:,10]); vals[:,[6,7,11,12,13]]*=1e-5;v=vals[:,-1];cols[10]='absleft'
  if f=='scores':v=vals[:,3];vals[:,5]*=1e-6;cols[5]='MSEgainMillions'
  if f=='states':v=vals[:,-1]
  if not j:o.writerow(['depth','H','cost','model',bucket,*cols,'wins','minusb','r8','r9','r10','r11','r12'])
  o.writerow([*key,*[round(i,7) for i in [*vals.sum(0),sum(v>0),sum(v)-max(v),*v]]])

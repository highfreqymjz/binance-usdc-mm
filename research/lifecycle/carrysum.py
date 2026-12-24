import csv,collections,numpy as np
d=collections.defaultdict(list)
for x in csv.DictReader(open('carry.csv')):d[tuple(x[v] for v in ['tag','window','model','cap','cost','rule'])].append([float(x[v]) for v in list(x)[7:]])
w=csv.writer(open('carry_all.csv','w'));w.writerow('tag window model cap cost rule steps add keep cancel replace lots absleft area held peak closed cash mark gross turnover net wins r8 r9 r10 r11 r12'.split())
for key,v in d.items():
 a=np.array(v);assert len(a)==5;a[:,6]=abs(a[:,6]);a[:,11:]*=1e-5;z=a.sum(0);z[9]=a[:,9].max();w.writerow([*key,*np.round(z,7),sum(a[:,-1]>0),*np.round(a[:,-1],7)])

import csv,collections,numpy as np
d=collections.defaultdict(list)
for x in csv.DictReader(open('rank.csv')):
 d[x['sweep'],x['late'],x['mode'],x['rank']].append([float(x[k]) for k in ['lots','total','closed','open','area','mark1s','markedlots']])
w=csv.writer(open('rank_summary.csv','w'));w.writerow('sweep late mode rank lots total closed open area tickPerLot oneSec wins'.split())
for k,v in d.items():
 assert len(v)==14
 a=np.array(v);t=a.sum(0)
 w.writerow([*k,*np.round(t[:5],7),round(t[1]*1e5/t[0],5),round(t[5]/t[6],5),sum(a[:,1]>0)])

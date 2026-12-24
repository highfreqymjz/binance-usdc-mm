import csv,json
from collections import defaultdict
d=defaultdict(list);support=defaultdict(list)
for r in csv.DictReader(open('forward_curve.csv')):
 d[r['side']+r['run']].append([int(r['start']),int(r['end']),*[round(float(r[c]),11) for c in ('p','j','g','p_hat','j_hat','g_hat')]])
for r in csv.DictReader(open('curves.csv')):
 support[r['side']+r['run']].append([int(r['u']),int(r['until']),int(r['hits']),int(r['spells'])])
s=open('template.html').read().replace('/*DATA*/',json.dumps([d,support],separators=(',',':')))
open('index.html','w').write(s)

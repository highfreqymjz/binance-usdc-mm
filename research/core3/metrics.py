from pathlib import Path
import csv,json,statistics
p=json.load(open('selected.json'))
print('moves',p['price_moves'])
for name in ['total','nonoverlap']:
 s=p[name];print(name,s['selected'],s['common']['n'],s['common']['vs_mid'],s['common']['M2_vs_M1'],s['incremental'])
print('errors',p['selected_attribution']['identified_n'],p['selected_attribution']['signed_mse'])
s=json.load(open('stopped.json'))
print('stopped',s['scored'],s['excluded'],s['gain_per_mark'],s['stale_sides'],s['all'],s['strict'],s['inclusive'])
q=list(csv.DictReader(open('forecast.csv')))
r=json.load(open('value.json'))
print('events',r['n'],r['hidden'],r['reverse_n'],r['reverse_done'])
for m,v in r['scores'].items():
 print(m,*[round(v[j],7) for j in ('hidden_brier','pending_crps','excess_crps','strict_brier','inclusive_brier')],v['strict'])
 for side in ('0.0','1.0'):
  vals=sorted(float(x['edge']) for x in q if x['side']==side and float(x[m+'_strict_forecast'])>0 and float(x['strict']))
  print('ask' if side=='0.0' else 'bid',len(vals),sum(vals),sum(vals[:-2]),vals[-2:])
 print('inclusive',v['inclusive'])
for root in [Path('../native'),Path('.')]:
 values=[]
 with open(root/'data/native.tsv') as frames,open(root/'data/stages.tsv') as stages:
  for l in stages:
   a,b,c,d,e,*_=map(int,l.split());t=int(next(frames).split('\t',1)[0])
   values.append((e-t,c-b))
 print(root,'overall <= 200us,2ms; apply <= 500us',len(values),*[sum(v[i]<=bound for v in values)/len(values) for i,bound in ((0,200000),(0,2000000),(1,500000))])

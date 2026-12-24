import csv,json,numpy as np
from collections import Counter
from pathlib import Path
reports=list(map(json.loads,open('report')))
last=reports[-1]
p=last['pipeline']
print('refusals',Counter(x['pipeline']['refusal'] for x in reports))
print('timings',p['timings'])
print('installs',p['model_installs'],p['parameter_installs'])
print('fit',p['fit_diagnostics']['fit'])
for key in ('cost','last_error','resynchronizations'):
 print(key,str(p[key])[:900])
rows=list(csv.DictReader(open('forecast.csv')))
def mean(x):
 return round(float(np.mean(x)),6) if x else None
def stats(rows):
 strict=[r for r in rows if int(float(r['strict']))]
 full=[r for r in strict if r['exit_ticks']]
 print('n/strict/complete',len(rows),len(strict),len(full),'observed',mean([float(r['strict']) for r in rows]),'mass Book/Flow',
   *[mean([float(r[k+'_hit']) for r in rows]) for k in ('book','flow')])
 print('paired delta from stop',mean([float(r['exit_ticks'])-float(r['edge']) for r in full]),'loss share',mean([float(r['exit_ticks'])<0 for r in full]))
 for k in ('book','flow'):
  pos=[r for r in rows if float(r[k+'_strict_forecast'])>0]
  hit=[r for r in pos if int(float(r['strict']))]
  done=[r for r in hit if r['exit_ticks']]
  print(k,'eligible/hit/done',len(pos),len(hit),len(done),'stop,paired sum',sum(float(r['edge']) for r in hit),sum(float(r['exit_ticks']) for r in done))
stats(rows)
for s in (0,1):
 print('side',s)
 stats([r for r in rows if int(float(r['side']))==s])
print('exit panel',json.load(open('value.json'))['exits'])
times=[int(r['origin']) for r in rows]
start=times[0]
blocks={}
for row,t in zip(rows,times):
 block=blocks.setdefault((t-start)//60000000000,[])
 block.append(row)
for idx,block in blocks.items():
 print('minute',idx,'strict',int(sum(float(r['strict']) for r in block)),'book/flow Brier',*[mean([(float(r[k+'_hit'])-float(r['strict']))**2 for r in block]) for k in ('book','flow')])
for name in ['book','flow']:
 selected=[r for r in rows if float(r[name+'_strict_forecast'])>0 and int(float(r['strict']))==1]
 completed=[r for r in selected if r['exit_ticks']]
 print(name,'unresolved',len(selected)-len(completed),'paired subtotal',sum(float(r['exit_ticks']) for r in completed))
for side in (0,1):
 a=[r for r in rows if int(float(r['side']))==side and r['exit_ticks']]
 if not a:continue
 print(side,'paired quantiles',np.percentile([float(r['exit_ticks']) for r in a],[0,5,50,95,100]),'mean risk exposure',mean([float(r['exit_area_lot2_seconds']) for r in a]))
train=list(csv.DictReader(open('train.csv')))
p0=mean([float(r['strict']=='True') for r in train])
for panel in [rows,[r for r in rows if not int(float(r['stale']))]]:
 print('population,frequency,prev frequency',len(panel),mean([float(r['strict']) for r in panel]),p0)
 print('frozen constant brier',mean([(float(r['strict'])-p0)**2 for r in panel]))
 for name in ('book','flow'):
  print(name,'positive, Brier, J MSE',sum(float(r[name+'_strict_forecast'])>0 for r in panel),
      mean([(float(r['strict'])-float(r[name+'_hit']))**2 for r in panel]),
      mean([(float(r['strict_value'])-float(r[name+'_strict_forecast']))**2 for r in panel]))
for side in (0,1):
 paired=[r for r in rows if int(float(r['side']))==side and int(float(r['strict'])) and all(r[k+'_conditional'] for k in ('book','flow'))]
 print('common hit conditional mse',side,len(paired),*[mean([(float(r['edge'])-float(r[k+'_conditional']))**2 for r in paired]) for k in ('book','flow')])

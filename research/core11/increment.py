import json,csv,collections
import numpy as np
from pathlib import Path
for path in [Path('../core10'),Path('.')]:
    r=list(map(json.loads,open(path/'report')))
    s=r[-1]['math_cost']
    print(path,'commit per applied',s['core_commit']['calls']/sum(1 for _ in open(path/'data/stages.tsv')))
    print('rejections sampled',collections.Counter(str((x['pipeline']['fit_diagnostics']['fit'] or {}).get('rejection'))[:90] for x in r))
rows=list(csv.DictReader(open('forecast.csv')))
for side in (0,1):
    a=[r for r in rows if int(float(r['side']))==side and r['book_exit_energy'] and r['flow_exit_energy']]
    print('common joint completion energy',side,len(a),*[np.mean([float(r[m+'_exit_energy']) for r in a]) for m in ['book','flow']] if a else [])
    for k in ('book','flow'):
        b=[r for r in rows if int(float(r['side']))==side and float(r[k+'_strict_forecast'])>0]
        e=[r for r in b if int(float(r['strict']))]
        c=[r for r in e if r['exit_ticks']]
        print(side,k,'positive,hit,full,stop sum,completed sum',len(b),len(e),len(c),sum(float(r['edge']) for r in e),sum(float(r['exit_ticks']) for r in c))

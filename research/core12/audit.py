import csv,statistics,json
from pathlib import Path
for root in [Path('../core11'),Path('.')]:
    with open(root/'events.csv') as f:
        rows=list(csv.DictReader(f))
    print(root,'opportunities',len(rows))
    for side in ('0','1'):
        a=[x for x in rows if x['side']==side and x['strict']=='True']
        b=[x for x in a if x['exit_ticks']]
        print('ask' if side=='0' else 'bid','strict,complete,multi,edge,exit,ms',
              len(a),len(b),sum(float(x['exit_generations'])>1 for x in b),
              statistics.mean(float(x['edge']) for x in a),
              statistics.mean(float(x['exit_ticks']) for x in b),
              statistics.median(float(x['exit_duration_ms']) for x in b))
    print('mean strict/inclusive',*[json.load(open(root/'stopped.json'))[k] for k in ('strict','inclusive')])

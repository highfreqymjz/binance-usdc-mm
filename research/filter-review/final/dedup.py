import json,sys
from decimal import Decimal
for line in sys.stdin:
    d=json.loads(line)['data']
    if d['e']=='depthUpdate':
        for s in 'ba':
            print(*(int(Decimal(p)*100) for p,_ in d[s]))

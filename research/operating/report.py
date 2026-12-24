from pathlib import Path
import json,csv
from collections import Counter
root=Path(__file__).parent
data={p.stem:json.loads(p.read_text()) for p in root.glob('*.json') if '-' not in p.name}
assert len(data)==14
for k in ('keep','refill','rejoin','fast_cancel','cycle','state_cycle','initial_cycle','evolving_cycle','covered','state','initial','evolving'):
    for suffix in ('000','010','001','011','100','110','101','111'):
        items=[v for v in data.values() if k+suffix in v]
        if k.split('_')[0] in ('covered','state','initial','evolving'):
            items=[v for v in items if 'evolving000' in v]
        rows=[v[k+suffix] for v in items]
        def total(f):return sum(r.get(f,0) for r in rows)
        print(k+suffix,len(items),total('lots'),*(round(total(f),6) for f in ('marked','closed','open_mark','turnover','completed','open_lots','through_lots')),
              round(total('marked')-sum(v['keep'+suffix]['marked'] for v in items),6),sum(r['marked']>0 for r in rows))
for k in ('core13','core14'):
    obj=json.loads((root/(k+'-delay.json')).read_text())
    delay=obj.pop('cancellation')
    assert obj==json.loads((root.parent/k/'policy.json').read_text())
    for name,r in delay.items():
        c=r.pop('after_ns')
        print(k,name,r,len(c),max([r['increment']]+[a-b for t,a,b in c]))
    assert delay['withdraw_all']['increment']==-obj['policy']['both']['all']['gross']
for suffix in ('000','001','010','011'):
    durations=Counter()
    for key in data:
        with (root/(key+'.csv')).open() as f:
            for r in csv.DictReader(f):
                if r['variant']=='keep' and r['front']+r['late']+r['sweep']==suffix:
                    durations[int(r['ns'])]+=int(r['lots'])
    mass=sum(durations.values())
    n=0
    for t in sorted(durations):
        n+=durations[t]
        if n*2>=mass:
            print('exit',suffix,mass,t/1e9)
            break

# Synthetic reference feeds ONLY to exercise schema and order. Never emit these as results.
from tempfile import TemporaryDirectory
from pathlib import Path
from live import run
import json,numpy as np
with TemporaryDirectory() as root:
 p=Path(root)/'test';seq=0
 with open(p,'w') as f:
  def put(kind,t,x):
   global seq
   print(json.dumps([seq,kind,t,t//1000,x]),file=f);seq+=1
  for j,line in enumerate(open('../core8/stream.jsonl')):
   o=json.loads(line);d=o['data'];kind=d['e']
   if kind not in ('aggTrade','bookTicker','markPriceUpdate'):continue
   t=d['E']*1000+10000 if j==0 else max(t+1,d['E']*1000+10000)
   if not j:
    start=t;put('clock',t,[t-2000,t//1000-2,t//1000-1])
   if t-start>125000000:break
   if kind=='bookTicker':
    for a,b in [('book','ETHUSDT'),('spot','ETHUSDT'),('spot','USDCUSDT')]:put(a,t,{'data':dict(d,s=b)})
   put('book' if kind=='bookTicker' else 'trades',t,o)
  put('end',t,'complete')
 run(p,str(p))
 assert len(np.load(str(p)+'_5.npz')['Y'])>0
 import subprocess,sys;subprocess.run([sys.executable,'live_score.py',str(p)],check=True)

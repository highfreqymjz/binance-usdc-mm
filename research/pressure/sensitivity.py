import csv
import numpy as np
from pathlib import Path
from verification.study_pressure import auc
base=Path(__file__).parent
for panel in ['audit15','audit16','prior','holdout']:
 for h in [250,1000]:
  rows=list(csv.DictReader((base/panel/f'{h}.csv').open()))
  def series(k):
   return np.array([float(r[k]) for r in rows]).reshape(-1,2).sum(axis=1)
  t=np.array([int(r['start']) for r in rows[::2]])
  minute=(t-t[0])//60000000000
  y=series('actual_flow')>0
  a,b=series('hawkes_flow'),series('recent_flow')
  def delta(m):
   return round(auc(a[m],y[m])-auc(b[m],y[m]),5)
  ds=[delta(minute!=i) for i in np.unique(minute)]
  print(panel,h,len(y),y.sum(),delta(minute>=0),min(ds),max(ds))

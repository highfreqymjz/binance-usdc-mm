import csv,sys
from pathlib import Path
for name in sys.argv[1:]:
 for file in ['score','fresh_score']:
  for r in csv.DictReader((Path(__file__).parent/name/(file+'.csv')).open()):
   if r['side']!='both':continue
   def val(k):
    return '-' if not r[k] else f"{float(r[k]):.5g}"
   print(name,file,r['ms'],r['target'],r['n'],*[val(k) for k in ('actual','joint_mean','recent_gain','joint_gain','recent_auc','joint_auc')])

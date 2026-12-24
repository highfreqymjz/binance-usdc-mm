from pathlib import Path
import json,sys
from verification.study_comparison import summary
base=Path(__file__).parent
old=Path.home()/'Desktop/high freq'
for x,p in [('audit15',old/'SOLUSDC-audit15'),('audit16',old/'SOLUSDC-audit16'),('prior',base.parent/'tokyo-public'),('holdout',base/'new')]:
 if x not in sys.argv: continue
 s=summary(p)
 (base/x/'selected.json').write_text(json.dumps(s,indent=2,allow_nan=False))
 print(x,s['total']['selected'],s['total']['direct']['M3_vs_M0'],s['total']['pairwise']['M0'],s['total']['direct']['M1_vs_M0'],s['m3_missing'])

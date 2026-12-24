import numpy as np,hashlib,zipfile
from pathlib import Path
for p in sorted(Path('.').glob('*.zip')):
 assert hashlib.sha256(p.read_bytes()).hexdigest()==Path(str(p)+'.CHECKSUM').read_text().split()[0]
 with zipfile.ZipFile(p) as z:
  with z.open(z.namelist()[0]) as f:
   a=np.loadtxt(f,delimiter=',',skiprows=int(p.name.startswith('futures')),usecols=(5,1))
 if a[0,0]>1e14:a[:,0]/=1000
 print(p,len(a),sum(np.diff(a[:,0])<0),flush=True)
 assert (np.diff(a[:,0])>=0).all()
 np.save(p.name.split('-aggTrades')[0],a)

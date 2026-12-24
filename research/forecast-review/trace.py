import csv,heapq
from pathlib import Path
for p in Path(__file__).parent.glob('1?-*.csv'):
    pending=[];ii=ix=zz=zr=0.;n=0;rows=[]
    for j,r in enumerate(csv.DictReader(p.open())):
        while pending and pending[0][0]<=int(r['start_ns']):
            _,_,i,x,z,e=heapq.heappop(pending)
            ii+=i*i;ix+=i*x
            if z is not None and e is not None:
                zz+=z*z;zr+=z*e;n+=int(z!=0)
        i,x,y=[float(r[k]) for k in ('imbalance','M2','y')]
        m=float(r['M1']) if r['M1'] else None
        z=x-i*(ix/ii) if ii else None
        if r['joint']:
            delta=z*(zr/zz); assert abs(m+delta-float(r['joint']))<1e-12
            rows.append(dict(index=j,n=n,zz=zz,z=z,coef=zr/zz,leverage=z*z/zz,m=m,x=x,y=y,delta=delta,gain=(y-m)**2-(y-m-delta)**2))
        heapq.heappush(pending,(int(r['available_ns']),j,i,x,z,y-m if m!=None else None))
    if 'selected' in p.name:
        for a in sorted(rows,key=lambda a:a['gain'])[:3]:print(p.name,{k:round(v,6) for k,v in a.items()})
    with (p.parent/('trace-'+p.name)).open('w') as f:
        w=csv.DictWriter(f,fieldnames=rows[0]);w.writeheader();w.writerows(rows)

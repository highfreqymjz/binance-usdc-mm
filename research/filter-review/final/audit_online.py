from verification.latent_study import data,calibration,MS
from pathlib import Path
from bisect import bisect_right
import json
root=Path('new')
trades,books=data(root)
times=[x[1] for x in trades]
_,hi=calibration(root)
moves=[]
prior=None
for i,line in enumerate(open(root/'wire10.tsv')):
    m,w,tx,k,b,a,*_=line.split()
    if k=='bookTicker' and prior!=(b,a):
        moves.append((i,int(m),int(w)))
        prior=b,a
assert len(books)==len(moves)
idx={v[0]:j for j,v in enumerate(moves)}
rows=[]
for line in open(root/'decisions.tsv'):
    i,m,start,end,*x=line.split()
    j=idx[int(i)]
    if j+1>=len(moves):continue
    for side in (0,1):
        if min(float(x[5*side+3]),float(x[5*side+4]))<=0:continue
        t=moves[j][2]+int(end)-int(m)+hi
        _,_,p,q=books[j]
        _,u,new,_=books[j+1]
        v=sum(r[4] for r in trades[bisect_right(times,t):bisect_right(times,u)] if r[2]==side and r[3]==p[side])
        rows.append(dict(i=i,side=side,obsolete=int(end)>=moves[j+1][1],stale=t>=u,censored=u>=times[-1],cross=v>q[side],touch=v>0,edge=(2*side-1)*(sum(new)/2-p[side])))
print(json.dumps(rows,indent=2))

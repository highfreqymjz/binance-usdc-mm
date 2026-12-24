import numpy as np
from pathlib import Path
for root in map(Path,('../core5','../core6','.')):
    a=[]
    end=0
    with (root/'data/native.tsv').open() as raw,(root/'data/stages.tsv').open() as stage:
        for row in stage:
            t,wall,decoded=map(int,next(raw).split('\t',3)[:3])
            start,prep,apply,commit,done,*_=map(int,row.split())
            idle=start-max(end,decoded)
            end=done
            a.append([decoded,start,done,idle])
    a=np.array(a,dtype=np.int64)
    print(root,'gap ms', np.percentile(a[:,3]/1e6,[50,99,100]))
    for rate in ('recorded','continuous'):
        last=0
        lat=[]
        for decoded,start,done,idle in a:
            last=max(decoded,last)+done-start+(idle if rate=='recorded' else 0)
            lat.append(last-decoded)
        print(rate,np.percentile(np.array(lat)/1e6,[50,99,100]))
for part in ('apply','tick','both'):
    lat=[]
    end=0
    for row,(decoded,start,done,idle) in zip(open('data/stages.tsv'),a,strict=True):
        _,prep,apply,commit,*_=map(int,row.split())
        last=max(decoded,end)+done-start+idle
        if part in ('apply','both'):last-=apply-prep
        if part in ('tick','both'):last-=done-commit
        end=last
        lat.append(end-decoded)
    print('zero',part,np.percentile(np.array(lat)/1e6,[50,99,100]))

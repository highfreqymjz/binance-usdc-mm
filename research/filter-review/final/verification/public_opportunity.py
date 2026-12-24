"""No trading dependencies. Log both endpoint conventions before settlement."""
from bisect import bisect_left,bisect_right
import csv,sys,time
from math import fsum
from pathlib import Path


def train(path):
    by_side=[[],[]]
    with path.open() as f:
        for r in csv.DictReader(f):
            s=int(r['side'])
            edge=float(r['edge'])
            strict=int(r['strict']=='True')
            inclusive=int(r['inclusive']=='True')
            by_side[s].append(((float(r['depth']),float(r['opposite']),float(r['age_ms']),float(r['silence_ms'])),
                               (float(r['hidden']),strict,inclusive,edge*strict,edge*inclusive)))
    return [Panel(rows) for rows in by_side]


class Panel:
    def __init__(self,rows):
        self.columns=[sorted(c) for c in zip(*(x for x,_ in rows))]
        self.rows=[(self.rank(x),y) for x,y in rows]

    def rank(self,x):
        return tuple(bisect_left(c,v)+bisect_right(c,v) for c,v in zip(self.columns,x,strict=True))

    def predict(self,x):
        a,b,c,d=self.rank(x)
        dist=[(a-i)**2+(b-j)**2+(c-k)**2+(d-l)**2 for (i,j,k,l),_ in self.rows]
        exact=min(dist)==0
        weights=[float(v==0) if exact else 1/v for v in dist]
        mass=fsum(weights)
        return [fsum(w*r[1][j] for w,r in zip(weights,self.rows))/mass for j in range(5)]


def observe(stream,output,models):
    last=book=None
    for i,line in enumerate(stream):
        mono,wall,tx,event,bid,ask,bq,aq,*_=line.split()
        if event=='aggTrade':
            last=int(mono)
        if event!='bookTicker' or book==(bid,ask):
            continue
        book=bid,ask
        if last is None:
            continue
        clock=time.monotonic_ns()
        depth=float(aq),float(bq)
        result=[m.predict((depth[s],depth[1-s],(int(wall)-int(tx)*10**6)/1e6,
                           (int(mono)-last)/1e6)) for s,m in enumerate(models)]
        print(i,mono,clock,time.monotonic_ns(),*result[0],*result[1],file=output,flush=True)


if __name__=='__main__':
    observe(sys.stdin,sys.stdout,train(Path('train.csv')))

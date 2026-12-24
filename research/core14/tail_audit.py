import json,sys
from pathlib import Path
sys.path.insert(0,'../binance-usdc-mm/verification')
from book_filter import observations,labels
from pending_service import tape
import numpy as np
for root in (Path('../core13'),Path('.')):
    seq=list(observations(root))
    rows=list(labels(root,seq))
    prints=list(tape(root))
    for side in (0,1):
        q=np.array([v[-1][side] for v in rows],float)
        largest=max(x[-2] for x in prints if x[2]==side)
        idx=int(q.argmax())
        peak=q[idx]
        share=(q[q==peak]**2).sum()/(q*q).sum()
        by_frontier={}
        for (i,t,*_),x in zip(seq,q):
            k=prints[i-1][1]
            by_frontier[k]=by_frontier.get(k,0.)+x*x
        print(root,side,'n,mean,m2,max_label,max_print,max_label_rows,peak_m2_share,largest_frontier_m2_share',len(rows),q.mean(),(q*q).mean(),peak,largest,(q==peak).sum(),share,max(by_frontier.values())/(q*q).sum())

"""Delayed publication and stopped volume. All ranks are public benchmarks."""
from bisect import bisect_right
from decimal import Decimal
from itertools import islice
import json
from pathlib import Path
import sys
import numpy as np
if __package__:
    from .queue_law import forecast
    from .stopped_value import PANELS
    from .matching import calibration, MS
    from .stopped_value import read
    from .stopped_attribution import survival
    from .study_adverse import ticks
else:
    from queue_law import forecast
    from stopped_value import PANELS
    from matching import calibration, MS
    from stopped_value import read
    from stopped_attribution import survival
    from study_adverse import ticks


def data(root):
    trades=[]
    changes=[]
    book=None
    with (root/'wire10.tsv').open() as w,(root/'data10/visibility.tsv').open() as v:
        for line,tape in zip(w,islice(v,2,None),strict=True):
            _,_,tx,k,b,a,B,A,m,p,_,q=line.split()
            t=int(tape.split()[1])
            if k=='aggTrade':
                trades.append((t,int(tx)*MS,int(m),ticks(p),Decimal(q)))
            elif k=='bookTicker' and (a,b)!=book:
                book=a,b
                changes.append((t,int(tx)*MS,(ticks(a),ticks(b)),(Decimal(A),Decimal(B))))
    for items in trades,changes:
        if any(y[1]<x[1] or y[0]<x[0] for x,y in zip(items,items[1:])):
            raise ValueError('regressed stream')
    return trades,changes


class Filter:
    """Renewal posterior on prior paths. Condition on last side and absence
    of a publication. Within each surviving path, count every still unseen
    print whose native upper timestamp precedes the decision. No time grid.
    """
    def __init__(self,trades,low):
        self.tx=np.array([x[1] for x in trades])
        self.visible=np.array([x[0] for x in trades])
        self.labels=np.array([x[2] for x in trades])
        self.prefix=np.cumsum([[float(x[4])*(x[2]==s) for s in (0,1)] for x in trades],axis=0)
        self.low=low
        self.index=None

    def release(self,t,s):
        self.last=t
        self.index=np.flatnonzero(self.labels[:-1]==s)

    def posterior(self,now):
        age=now-self.last
        if age<0:
            raise ValueError('future observation')
        i=self.index
        self.index=i=i[self.visible[i+1]-self.visible[i]>age]
        cut=self.visible[i]+age+self.low-MS
        observed=cut<self.tx[-1]
        i=i[observed]
        if not len(i):
            return None
        j=np.maximum(i,self.tx.searchsorted(cut[observed],side='right')-1)
        v=self.prefix[j]-self.prefix[i]
        return v


def release_time(changes,service,s,start,target,hi,include):
    """At each change restart behind displayed depth, carrying unserved
    volume. Only service strictly after local observation gets credited."""
    origin=max(changes[start][0]+hi,changes[start][1])
    if origin>=service[-1][1]:
        return None
    initial=target
    last=origin
    cash=area=Decimal(0)
    def outcome(stamp,done):
        exposure=area+target*target*(stamp-last)
        return dict(reverse_ms=(stamp-origin)/MS,reverse_observed=done,
                    exposure=float(exposure)/1e9,initial=float(initial),
                    residual=float(target),cash=float(cash))
    for i in range(start,len(changes)):
        t,u,p,d=changes[i]
        cut=max(t+hi,u)
        final=service[-1][1]
        stop=changes[i+1][1] if i+1<len(changes) else final
        if stop<=cut:
            continue
        ahead=d[s]
        j=bisect_right(service,cut,key=lambda x:x[1])
        while j<len(service):
            _,stamp,side,price,v=service[j]
            if stamp>stop or (stamp==stop and not include and i+1<len(changes)):
                break
            if side==s and price==p[s]:
                used=min(ahead,v)
                ahead-=used
                delta=min(target,v-used)
                area+=target*target*(stamp-last)
                last=stamp
                cash+=delta*price
                target-=delta
                if target==0:
                    return outcome(stamp,True)
            j+=1
    return outcome(service[-1][1],False)


def evaluate(prior,root,rows):
    train,_=data(prior)
    trades,changes=data(root)
    if train[-1][0]>=trades[0][0]:
        raise ValueError('captures overlap')
    filt=Filter(train,calibration(prior)[0])
    hi=calibration(root)[1]
    lookup={x[0]:i for i,x in enumerate(changes)}
    native=[x[1] for x in changes]
    stamps=[x[1] for x in trades]
    j=0
    latent=[]
    records=[]
    exits=[[],[]]
    for r in rows:
        t=r['origin']
        s=int(r['side'])
        while j<len(trades) and trades[j][0]<=t:
            filt.release(trades[j][0],trades[j][2])
            j+=1
        v=filt.posterior(t)
        if v is not None:
            p=v[:,s]
            r.update(silent_probability=float(np.mean(p>0)),silent_size=float(p.mean()),
                     silent_tail=float(np.mean(p>r['depth'])),opposing=float(v[:,1-s].mean()))
            latent.append([r['hidden'],np.mean(p>0),r['pending'],p.mean(),len(p)])
        i=lookup[t]
        _,_,prices,depth=changes[i]
        end,u,new,_=changes[i+1]
        if end!=r['stop']:
            raise ValueError('misaligned stop')
        volumes=[(stamp,q) for stamp_seen,stamp,side,price,q in
                 trades[bisect_right(stamps,t+hi):bisect_right(stamps,u)]
                 if side==s and price==prices[s] and stamp_seen>t]
        n=bisect_right(native,u)
        # Do not assign any recovery inside the terminal millisecond.
        while n<len(changes) and changes[n][2]==new:
            n=bisect_right(native,native[n])
        recovery=(2*s-1)*(sum(changes[n][2])-sum(new))/2 if n<len(changes) else None
        for inclusive,key in enumerate(('strict','inclusive')):
            lots=[q for stamp,q in volumes if inclusive or stamp<u]
            amount=max(Decimal(0),sum(lots,Decimal(0))-depth[s])
            if bool(amount)!=bool(r[key]):
                raise ValueError('inconsistent crossing')
            if recovery is not None:
                r[key+'_extended']=float(bool(amount))*(r['edge']+recovery)
                r[key+'_volume']=float(amount)*(r['edge']+recovery)
            if amount:
                records.append((key,s,max(lots)>depth[s],float(amount),r['width'],r['edge'],recovery))
            if inclusive and amount:
                for inc in (0,1):
                    x=release_time(changes,trades,1-s,i+1,amount,hi,inc)
                    if x is not None:
                        if x['reverse_observed']:
                            x['gross']=(2*s-1)*(x['cash']-x['initial']*prices[s])
                        exits[inc].append(x)
    result=dict(n=len(rows),hidden_supported=len(latent))
    if latent:
        y,p,q,m,k=np.array(latent).T
        result.update(hidden_rate=y.mean(),predicted=p.mean(),support=np.percentile(k,[0,50,100]).tolist(),
                      brier=((y-p)**2).mean(),pending_mae=abs(q-m).mean(),zero_mae=q.mean())
    for key in ('strict','inclusive'):
        chosen=[r for r in records if r[0]==key]
        out=dict(cross=len(chosen),single=sum(r[2] for r in chosen))
        for label,subset in [('all',chosen),('ask',[r for r in chosen if r[1]==0]),
                             ('bid',[r for r in chosen if r[1]==1]),('multi',[r for r in chosen if not r[2]])]:
            x=[r[3:] for r in subset if r[-1] is not None]
            if x:
                v,w,e,c=np.array(x).T
                out[label]=dict(n=len(x),lots=v.sum(),width=w.mean(),selection=(e-w).mean(),
                                edge=e.mean(),continuation=c.mean(),extended=(e+c).mean(),
                                weighted=float(v@(e+c)/v.sum()))
        result[key]=out
    result['exit']=[]
    for sample in exits:
        curve=survival(sample)
        if curve:
            closed=[r for r in sample if r['reverse_observed']]
            curve.update(residual=sum(r['residual'] for r in sample),
                         squared_sol_seconds=sum(r['exposure'] for r in sample),
                         gross_ticks=sum(r['gross'] for r in closed)/sum(r['initial'] for r in closed) if closed else None)
        result['exit'].append(curve)
    return result


def paired(train,test):
    columns=('silent_probability','silent_size','silent_tail','opposing')
    keys=('hidden','strict','inclusive','strict_extended','inclusive_extended',
          'strict_volume','inclusive_volume','strict_value','inclusive_value')
    train,test=([r for r in seq if 'silent_probability' in r and 'strict_extended' in r] for seq in (train,test))
    if max(r['stop'] for r in train)>=min(r['origin'] for r in test):
        raise ValueError('overlapping windows')
    result=dict(train=len(train),test=len(test))
    for name,features in [('visible',PANELS['visible']),('joint',PANELS['joint']),
                          ('filter',PANELS['visible']+columns),('combined',PANELS['joint']+columns)]:
        pairs=[]
        for side in (0,1):
            a,b=([r for r in seq if r['side']==side] for seq in (train,test))
            pairs.extend(zip(b,forecast(a,b,features,keys),strict=True))
        scores={}
        for k in keys:
            y,x=np.array([(r[k],p[k]) for r,p in pairs]).T
            scores[k]=dict(mse=np.mean((x-y)**2),zero=np.mean(y*y))
        for k in ('strict','inclusive'):
            y,x,b=np.array([(r[k+'_extended'],p[k+'_extended'],p[k+'_value']) for r,p in pairs]).T
            scores[k+'_extended'].update(no_continuation=np.mean((b-y)**2),
                positive=int(sum(x>0)),selected=float(y[x>0].sum()),all=float(y.sum()),
                selected_hits=sum(int(r[k]) for r,p in pairs if p[k+'_extended']>0))
        keep=[r for r,p in pairs if min(p['strict_extended'],p['inclusive_extended'])>0]
        scores['both_positive']=dict(n=len(keep),**{k:dict(count=sum(r[k] for r in keep),
            edge=sum(r[k+'_extended'] for r in keep),volume=sum(r[k+'_volume'] for r in keep))
            for k in ('strict','inclusive')})
        result[name]=scores
    return result


if __name__=='__main__':
    prior,train_dir,test_dir,train_file,test_file=map(Path,sys.argv[1:])
    train,test=(list(read(p)) for p in (train_file,test_file))
    evaluate(prior,train_dir,train)
    result=evaluate(prior,test_dir,test)
    result['paired']=paired(train,test)
    print(json.dumps(result,indent=2,allow_nan=False))

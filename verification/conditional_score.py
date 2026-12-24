"""Settle predictions written at the native observation cut. No fitting."""
from bisect import bisect_left, bisect_right
from collections import Counter
import json
import sys
from pathlib import Path
import numpy as np
if __package__:
    from .continuous_cash import read
    from .matching import calibration, MS
else:
    from continuous_cash import read
    from matching import calibration, MS


def realized(fills,jump):
    b,a=fills
    return [b,a,b*b,a*a,b*jump,a*jump,b*a,jump,jump*jump]


def score(y, forecasts, width):
    y=np.asarray(y,float)
    if not len(y):
        return {'n':0}
    def measure(v):
        return width*(v[:,0]+v[:,1])+v[:,4]-v[:,5]
    def moments(v):
        x=v.mean(axis=0)
        return dict(mean=x.tolist(),conditional=[x[4+i]/x[i] if x[i] else None for i in (0,1)],
                    spread=(width*(v[:,0]+v[:,1])).mean(),selection=x[4]-x[5],net_second=x[2]+x[3]-2*x[6],gross=measure(v).mean())
    result={'n':len(y),'actual':moments(y)}
    for key,v in forecasts.items():
        v=np.broadcast_to(v,y.shape)
        if not np.isfinite(v).all():
            raise ValueError('nonfinite forecast')
        price=np.divide(v[:,4:6],v[:,:2],out=np.full_like(v[:,:2],np.nan),where=v[:,:2]>0)
        errors=[]
        for s in (0,1):
            mask=y[:,s]>0
            if not mask.any() or not np.isfinite(price[mask,s]).all():
                errors.append(None)
            else:
                errors.append(np.average((price[mask,s]-y[mask,7])**2,weights=y[mask,s]))
        result[key]=dict(**moments(v),mse=((v-y)**2).mean(axis=0).tolist(),
                         conditional_mse=errors,gross_mse=np.mean((measure(v)-measure(y))**2))
    # Paired loss differences. Leave out one observation at a time to
    # detect sign changes driven by one extreme print, without trimming.
    pairs={}
    for a,b in zip(forecasts,list(forecasts)[1:]):
        def loss(key):
            return (measure(np.broadcast_to(forecasts[key],y.shape))-measure(y))**2
        delta=loss(a)-loss(b)
        item=dict(mean=delta.mean(),wins=int((delta>0).sum()),losses=int((delta<0).sum()))
        if len(delta)>1:
            loo=(delta.sum()-delta)/(len(delta)-1)
            item.update(min_leave_one_out=loo.min(),max_leave_one_out=loo.max())
        pairs[a+' to '+b]=item
    result['paired']=pairs
    return result


def endpoints(predictions):
    # The frozen packet law stops on the final BBO of the change millisecond.
    # Use it only as a label. Earlier decisions in that millisecond expire.
    final={row[0]:row[1] for row in predictions}
    for current,nxt in zip(predictions,predictions[1:]):
        yield current,nxt[0],final[nxt[0]],nxt[2]


def prefix_fills(printed, stop_prints, px, size, ahead):
    """One global prefix per stopping cut; no Cartesian product of leg fills."""
    volume=list(printed)
    def fills():
        return tuple(min(size,max(0,n-a)) for n,a in zip(volume,ahead,strict=True))
    out=[fills()]
    for _,s,p,n in stop_prints:
        if px[1-s]!=p:
            continue
        volume[1-s]+=n
        f=fills()
        if f!=out[-1]:
            out.append(f)
    return out


def paired_bounds(fills, width, jump, forecasts):
    def gross(b,a):
        return width*(b+a)+jump*(b-a)
    money=[gross(*q) for q in fills]
    pred=[width*(v[0]+v[1])+v[4]-v[5] for v in forecasts]
    # Compare both sides of the *same* feasible match history.
    delta=[[(a-x)**2-(b-x)**2 for x in money] for a,b in zip(pred,pred[1:])]
    return [[min(x),max(x)] for x in [money,*delta]]


def policy_audit(rows):
    """Paired diagnostic versus abstaining. No fees, private priority or inventory."""
    def aggregate(items):
        if not items:
            return dict(n=0)
        pred,strict,lo,hi,filled=map(np.asarray,zip(*items))
        return dict(n=len(items),filled=int(filled.sum()),pred=float(pred.sum()),
                    gross=float(strict.sum()),lower=float(lo.sum()),upper=float(hi.sum()),
                    positive=int((strict>0).sum()),negative=int((strict<0).sum()),
                    worst=float(strict.min()),best=float(strict.max()))
    return {k:aggregate([r for r in rows if cond(r)]) for k,cond in (
        ('all',lambda r:True),('positive_forecast',lambda r:r[0]>0),
        ('nonpositive_forecast',lambda r:r[0]<=0))}


def cancellation_steps(px,size,jump,now,prints,allow,steps):
    """Withdrawal value lost at each matching-time breakpoint, strict queue front."""
    left=[size,size]
    half=(px[1]-px[0])/2
    for t,s,p,n in prints:
        if allow[s] or not left[s] or not n or p!=px[1-s]:
            continue
        amount=min(n,left[s])
        left[s]-=amount
        gross=amount*(half+(2*s-1)*jump)
        if t<=now:
            raise ValueError('nonfuture service')
        loss,benefit=steps.get(t-now,(0.,0.))
        steps[t-now]=(loss+max(-gross,0),benefit+max(gross,0))


def protection(steps):
    avoided=sum(a for a,b in steps.values())
    missed=sum(b for a,b in steps.values())
    curve=[]
    a,b=avoided,missed
    for delay,(loss,benefit) in sorted(steps.items()):
        a-=loss
        b-=benefit
        curve.append((delay,a,b))
    return dict(avoided=avoided,missed=missed,increment=avoided-missed,after_ns=curve)


def settle(root):
    if __package__:
        from .operating import target
    else:
        from operating import target
    delay={k:{} for k in ('withdraw_all','state','initial','evolving')}
    books,trades,limits=read(root)
    _,upper=calibration(root)
    with (root/'data/conditional.jsonl').open() as f:
        size,iid,state,share=json.loads(next(f))
        predictions=list(map(json.loads,f))
    stamps=[x[0] for x in trades]
    counts=Counter()
    rows=[]
    latency=[]
    bounds=[]
    diagnostics=[]
    ambiguous=0
    index=0
    for current,stop,new,ns in endpoints(predictions):
        tx,px,start,done,result=current
        if start>done or done>ns or tx>stop:
            raise ValueError('noncausal prediction')
        latency.append((done-start)/1000)
        if 'Ok' not in result:
            counts[result['Err']]+=1
            continue
        now=max(done+upper,tx*MS)
        if stop*MS<=now:
            counts['already_changed']+=1
            continue
        if stop*MS>=stamps[-1]:
            counts['censored']+=1
            continue
        while index<len(books) and books[index][1]<done+upper:
            index+=1
        if index==len(books) or books[index][0]!=tx*MS or books[index][2][::-1]!=tuple(px):
            counts['unaligned']+=1
            continue
        if any(size<limits['min_quantity'] or size*p<limits['min_notional_product_atoms'] for p in px):
            counts['below_minimum']+=1
            continue
        depth=books[index][3][::-1]
        printed=[0,0]
        left=bisect_right(stamps,now)
        right=bisect_left(stamps,stop*MS)
        for _,s,p,n in trades[left:right]:
            if px[1-s]==p:
                printed[1-s]+=n
        jump=(sum(new)-sum(px))/2
        actions=[(False,False)]+[target(px[::-1],v) for v in (state,*result['Ok'][1:])]
        for steps,allow in zip(delay.values(),actions,strict=True):
            cancellation_steps(px,size,jump,now,trades[left:right],allow,steps)
        tied=trades[right:bisect_right(stamps,stop*MS)]
        feasible=prefix_fills(printed,tied,px,size,(0,0))
        ambiguous+=len(feasible)>1
        front=realized(feasible[0],jump)
        inclusive=realized(feasible[-1],jump)
        display=realized(prefix_fills(printed,(),px,size,depth)[0],jump)
        bounds.append(paired_bounds(feasible,(px[1]-px[0])/2,jump,[iid,state,*result['Ok'][1:]]))
        w=(px[1]-px[0])/2
        for key,legs in (('both',(0,1)),('bid',(0,)),('ask',(1,))):
            v=result['Ok'][2]
            forecast=sum(w*v[i]+(1-2*i)*v[4+i] for i in legs)
            cash=[sum(q[i]*(w+(1-2*i)*jump) for i in legs) for q in feasible]
            diagnostics.append((key,forecast,cash[0],min(cash),max(cash),any(feasible[0][i] for i in legs)))
        rows.append((front,display,inclusive,result['Ok'][1],result['Ok'][2],(px[1]-px[0])/2))
    if not rows:
        raise ValueError(str(counts))
    y,display,inclusive,model,path,width=map(np.asarray,zip(*rows))
    scored=score(y,dict(independent=iid,conditional=state,hawkes=model,evolving=path),width)
    return dict(cancellation={k:protection(v) for k,v in delay.items()},
                policy={k:policy_audit([r[1:] for r in diagnostics if r[0]==k]) for k in ("both","bid","ask")},
                ambiguous=ambiguous,order_bounds=dict(zip(
                ['gross','state_gain','initial_gain','evolving_gain'],np.mean(bounds,axis=0).tolist(),strict=True)),
                predictions=len(predictions),excluded=dict(counts),last_unsettled=1,
                rate_share=share,elapsed_us=np.percentile(latency,[50,99,100]).tolist(),
                front=scored,inclusive=score(inclusive,{},width),display=score(display,{},width))
if __name__=='__main__':
    print(json.dumps(settle(Path(sys.argv[1])),indent=2,allow_nan=False))

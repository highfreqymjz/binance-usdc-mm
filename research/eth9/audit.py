"""Public-only ETHUSDC. Side 0 bid, 1 ask. Integer ticks, lots, ns."""
from bisect import bisect_left as left, bisect_right as right
from collections import defaultdict
from pathlib import Path
import sys, csv, heapq, math
M=10**6
S=1000*M
K=(1,-1)
MODES='trade cap pro front first same through sweep late strict venue'.split()
EXITS='touch pin rescue'.split()

def read(f):
    return [tuple(map(int,next(f).split())) for _ in range(int(next(f)))]

class Tape:
    def __init__(self,path):
        self.name=path.stem
        with path.open() as f:
            self.b=read(f)
            self.t=read(f)
            self.d=[tuple(tuple(map(int,next(f).split()))[1:] for _ in range(2)) for i in range(int(next(f)))]
            self.w=read(f)
        self.venue=None
        if path.with_suffix('.venue').exists():
            with path.with_suffix('.venue').open() as f:self.venue=read(f)
        self.bt=[x[0]*M for x in self.b]
        self.tt=[x[0]*M for x in self.t]
        self.wt=[x[0] for x in self.w]
        self.wm=[x[1]*M for x in self.w]
        self.wn=[x[-1] for x in self.w]
        for v in (self.bt,self.tt,self.wt,self.wm,self.wn):
            assert all(a<=b for a,b in zip(v,v[1:]))
        self.end=min(self.bt[-1],self.tt[-1])
        self.acts=defaultdict(dict)
        for l in path.with_suffix('.actions').open():
            i,kind,*a=l.split()
            self.acts[kind][int(i)]=tuple(map(int,a))
        self.select('trade')
        self.frozen=[]

    def select(self,mode):
        self.mode=mode
        self.tr=self.venue if mode=='venue' else self.t
        self.ts=[x[0]*M+(M-1 if mode=='late' else 0) for x in self.tr]
        self.adjust=mode in ('cap','pro','front')
    def book(self,u):
        return self.b[max(0,right(self.bt,u)-1)]
    def mid(self,u):
        x=self.book(u)
        return (x[1]+x[2])/2
    def feedback(self,u):
        # The original feed (not the alternate execution stream) must also pass u.
        return max(right(self.wm,u),left(self.wn,right(self.tt,u)+1),right(self.wt,u))
    def level(self,i,s,p):
        w=self.w[i]
        if p==w[3-s]:return w[5-s]
        d=self.d[w[6]][1-s]
        j=p-d[0]+1
        return d[j] if 1<=j<len(d) else 10**15
    def post(self,i,s,p,n):
        u=self.wt[i];b=self.book(u)
        if K[s]*(p-b[1+s])>=0:return None
        rel=K[s]*(p-b[2-s])
        v=0 if rel>0 else b[4-s] if not rel else self.level(i,s,p)
        return [p,n,0 if self.mode=='first' else v,v,u]+([u] if self.mode=="strict" else [])

    def scan(self,o,s,until):
        """Order is live on [start,until). Last quote of each ms follows its prints."""
        p,n,a,d,start=o[:5]
        assert until>=start
        k=K[s];fills=[]
        j=left(self.ts,max(start,(o[5]//M+1)*M) if len(o)>5 else start);stop=left(self.ts,until)
        # Quote reductions in an arrival ms are already in initial size.
        z=right(self.bt,start) if self.adjust else len(self.bt)
        while n:
            trade=self.ts[j] if j<stop else until
            if z<len(self.bt) and self.bt[z]+M-1<trade:
                z=right(self.bt,self.bt[z],z)
                b=self.b[z-1];r=k*(b[2-s]-p)
                if r>0:continue
                new=b[4-s] if r==0 else 0
                if new<d:
                    if self.mode=='pro':a=math.ceil(a*new/d)
                    if self.mode=='front':a=max(0,a-(d-new))
                    a=min(a,new)
                d=new
                continue
            if j==stop:break
            _,side,px,v=self.tr[j];j+=1
            if side==s or v<=0 or k*(px-p)>0:continue
            if px!=p:
                if self.mode=='same':continue
                a=d=0
                u=n if self.mode=='sweep' else min(v,n)
            else:
                d=max(0,d-v)
                used=min(v,a);a-=used
                u=0 if self.mode=='through' else min(v-used,n)
            if u:
                n-=u
                fills.append((trade,u,px!=p))
        o[1:5]=[n,a,d,until]
        return fills

    def reconcile(self):
        # Independent implementation of the previous live order accounting.
        q=cash=lots=crossed=0
        orders=[None,None]
        opened=[None,None]
        def close(s,when):
            if opened[s]:
                i,p,v=opened[s]
                self.frozen.append((i,s,p,v,when))
                opened[s]=None
        def advance(end):
            nonlocal q,cash,lots,crossed
            for s,o in enumerate(orders):
                if not o:continue
                for u,v,c in self.scan(o,s,end):
                    q+=K[s]*v;cash-=K[s]*v*o[0];lots+=v;crossed+=c*v
                if not o[1]:orders[s]=None
        for i,row in self.acts['joint'].items():
            a=self.wt[i]
            advance_ends=max(self.wm[i],self.wt[i-1] if i else 0)
            advance(advance_ends)
            assert row[0]==q,(self.name,i,q,row)
            old=[o[1] if o else 0 for o in orders]
            advance(a)
            for s in range(2):
                if not orders[s]:close(s,a)
            if old!=[o[1] if o else 0 for o in orders]:continue
            for s in range(2):
                if row[1+s]==1:continue
                close(s,a)
                orders[s]=None
                if row[1+s]==2:
                    p=row[3+s];other=orders[1-s]
                    if not other or K[s]*(p-other[0])<0:
                        orders[s]=self.post(i,s,p,row[5+s])
                        if orders[s]:opened[s]=(i,p,row[5+s])
        advance(self.end)
        for s in (0,1):close(s,self.end)
        return lots,crossed,q,(cash+q*self.mid(self.end))*1e-5

    def frozen_stats(self):
        # Only a fixed-order diagnostic. A counterfactual fill may change later decisions.
        values=[0]*10
        for i,s,p,v,end in self.frozen:
            o=self.post(i,s,p,v)
            assert o is not None
            for t,u,c in self.scan(o,s,end):
                k=int(c)*5
                values[k]+=u
                if t+S<=self.end:
                    values[k+1]+=u
                    m=self.mid(t-1)
                    values[k+2]+=K[s]*u*(m-p)
                    values[k+3]+=K[s]*u*(self.mid(t+S)-m)
                    values[k+4]+=K[s]*u*(self.mid(t+S)-p)
        return values

    def exit_index(self,i,s,fills):
        # A partial amount is final only after the cancellation watermark.
        filled=sum(x[1] for x in fills)
        t=fills[-1][0] if filled==self.acts['shadow'][i][5+s] else self.wt[i+1]
        return max(i+1,self.feedback(t))

    def reverse(self,i,s,p,fills,action,end):
        # Submit only after public receipt of all entry prints and end of entry order.
        j=self.exit_index(i,s,fills)
        side=1-s;qty=sum(x[1] for x in fills)
        o=None;out=[];expire=fills[-1][0]+60*S
        while j<len(self.w) and self.wt[j]<end and qty:
            at=self.wt[j]
            px=self.w[j][3-side]
            if action=='rescue' and at<expire:
                px=K[s]*max(K[s]*px,K[s]*p+1)
            if not o or (o[0]!=px and action!='pin'):
                o=self.post(j,side,px,qty)
            j+=1
            if not o:continue
            until=end if action=='pin' else min(end,self.wt[j] if j<len(self.w) else end)
            for t,v,c in self.scan(o,side,until):
                qty-=v
                out.append((t,v,o[0]))
            if action=='pin':break
        return out

    def pnl(self,s,p,fills,out,end):
        n=sum(x[1] for x in fills)
        exits=sum(x[1] for x in out)
        cash=K[s]*sum(v*(px-p) for _,v,px in out)
        tail=K[s]*(n-exits)*(self.mid(end)-p)
        area=0;level=0;last=fills[0][0]
        for ts,v,_ in fills:
            area+=(ts-last)*level**2;level+=v;last=ts
        for ts,v,_ in out:
            assert ts>=last
            area+=(ts-last)*level**2;level-=v;last=ts
        assert level==n-exits>=0
        area+=(end-last)*level**2
        done=out[-1][0] if not level else end
        assert cash+tail==K[s]*(sum(v*px for _,v,px in out)+level*self.mid(end)-n*p)
        return cash,tail,area/S,level,done

    def evaluate(self):
        # score each shadow opportunity once. Live ledgers never overlap.
        runs={a:[0]*11 for a in EXITS+['online','conditional','filtered']}
        metrics=defaultdict(lambda:[0]*30)
        labels=defaultdict(lambda:[0.,0.,0.])
        pending=[]
        # Conditional tables and their pooled comparator share a watermark.
        tables=defaultdict(lambda:[[.5]*4 for _ in EXITS])
        value=defaultdict(lambda:[0.,0.,0.])
        for i,row in self.acts['shadow'].items():
            while pending and pending[0][0]<=i:
                _,_,bkt,profit,context,states=heapq.heappop(pending)
                if context is not None:
                    for k,state in enumerate(states):
                        tables[context][k][state]+=1
                        tables[None][k][state]+=1
                        value[context][k]+=profit[k]
                for k in range(3):labels[bkt][k]+=profit[k]
            if i+1>=len(self.w):continue
            start=self.wt[i];stop=min(self.wt[i+1],self.end)
            if stop<=start:continue
            if 2 not in row[1:3]:continue
            s=row[1:3].index(2);p=row[3+s];n=row[5+s]
            w=self.w[i];bkt=(p!=w[3-s],w[5-s]>w[4+s])
            # Freeze all flat-account decisions before consulting future prints.
            pick=max(range(3),key=lambda k:labels[bkt][k])
            chosen=EXITS[pick] if labels[bkt][pick]>0 else None
            active={a:(chosen if a in ('online','filtered') else a) for a,r in runs.items() if i>=r[0]}
            # The next cycle must wait for the quote withdrawal watermark
            # even if this attempt will be rejected or have no fills.
            for a,action in active.items():
                if action:runs[a][0]=self.feedback(stop)
            metrics['all'][0]+=1
            o=self.post(i,s,p,n)
            if not o:continue
            f=self.scan(o,s,stop)
            if not f:continue
            qty=sum(x[1] for x in f)
            expiry=f[-1][0]+60*S
            h=min(expiry,self.end)
            j=self.exit_index(i,s,f)
            context=None
            if j<len(self.w) and self.wt[j]<h:
                obs=self.w[j]
                context=(K[s]*(obs[2]+obs[3]-2*p)<0,obs[5-s]>obs[4+s])
            select=EXITS[max(range(3),key=lambda k:value[context][k])] if context is not None else 'touch'
            for a in ('conditional','filtered'):
                if active.get(a):active[a]=select
            paths=[self.reverse(i,s,p,f,a,h) for a in EXITS]
            if expiry<self.end:
                pay=[]
                for out in paths:
                    c,u,*_=self.pnl(s,p,f,out,h)
                    pay.append(c+u)
                states=[]
                if context is not None:
                    high=right(self.bt,h)
                    after=right(self.bt,self.wt[j])
                    rec=any(K[s]*(x[1]+x[2]-2*p)>=0 for x in self.b[after:high])
                    for k,out in enumerate(paths):
                        state=2*int(rec)+int(sum(x[1] for x in out)==qty)
                        states.append(state)
                        m=metrics[EXITS[k]]
                        m[19]+=1
                        m[20+state]+=1
                        for l,key in enumerate((None,context)):
                            cnt=tables[key][k]
                            m[24+l]+=sum((x/sum(cnt)-int(r==state))**2 for r,x in enumerate(cnt))
                heapq.heappush(pending,(self.feedback(h),i,bkt,pay,context,states))
            # Common horizon comparison on all fully observed 300s samples.
            for t,v,cross in f:
                for key in ('all','through' if cross else 'same'):
                    m=metrics[key]
                    m[1]+=v
                    if t+300*S>self.end:continue
                    m[2]+=v
                    pre=self.mid(t-1)
                    m[3]+=K[s]*v*(pre-p)
                    for col,dt in enumerate((1,5,30,60,300),4):
                        m[col]+=K[s]*v*(self.mid(t+dt*S)-pre)
            if expiry<self.end:
                hi=right(self.bt,expiry)
                lo=right(self.bt,f[-1][0])
                recovered=any(K[s]*((x[1]+x[2])/2-p)>=0 for x in self.b[lo:hi])
                bad=K[s]*(self.mid(f[-1][0]+S)-p)<0
                rebound=bad and any(K[s]*((x[1]+x[2])/2-p)>=0 for x in self.b[right(self.bt,f[-1][0]+S):hi])
                for action,out in zip(EXITS,paths):
                    m=metrics[action];m[9]+=1
                    full=sum(x[1] for x in out)==qty
                    m[10]+=int(recovered);m[11]+=int(full);m[12]+=int(recovered and full)
                    m[13]+=int(not recovered and not full)
                    m[14]+=int(bad);m[15]+=int(rebound)
                    m[16]+=int(bad and full);m[17]+=int(rebound and full)
                    gain=pay[EXITS.index(action)]
                    m[18]+=gain
                    m[26 if full else 27]+=gain
                    if bad:m[28 if rebound else 29]+=gain
            cache={}
            for a,action in active.items():
                if not action:continue
                if action not in cache:
                    out=paths[EXITS.index(action)]
                    if sum(x[1] for x in out)<qty and h<self.end:
                        out=self.reverse(i,s,p,f,action,self.end)
                    cache[action]=self.pnl(s,p,f,out,self.end)
                c,u,area,res,done=cache[action]
                r=runs[a]
                r[0]=max(r[0],self.feedback(done)) if not res else len(self.w)+1
                assert r[0]>i
                r[1]+=1;r[2]+=qty;r[3]+=c;r[4]+=u;r[5]+=area;r[6]+=res
                r[7]=max(r[7],(done-f[0][0])/S)
                r[8]+=sum(v for _,v,cross in f if cross)
                r[9]=max(r[9],r[3]+r[4]);r[10]=max(r[10],r[9]-r[3]-r[4])
        return metrics,runs

def audit(path):
    tape=Tape(path)
    base=next(x for x in csv.DictReader((Path(__file__).parent.parent/'eth8/segments.csv').open()) if x['segment']==tape.name and x['policy']=='joint')
    l,c,q,pnl=tape.reconcile()
    assert [l,c,q]==[int(float(base[k])) for k in ('lots','through','q')] and abs(pnl-float(base['mark']))<1e-9,(path,l,c,q,pnl,base)
    print(tape.name,'reconciled',l,c,q,pnl,flush=True)
    frozen=[]
    rows=[]
    for mode in MODES:
        if mode=='venue' and not tape.venue:continue
        tape.select(mode)
        vals=tape.frozen_stats()
        if mode=='trade':assert vals[0]+vals[5]==l and vals[5]==c
        frozen.append([tape.name,mode,*vals])
        metrics,runs=tape.evaluate()
        for key in ['all','same','through',*EXITS]:
            rows.append([tape.name,mode,'probe',key,*metrics[key]])
        for a,r in runs.items():
            rows.append([tape.name,mode,'cycle',a,*r[1:]])
    with path.with_suffix('.audit').open('w') as f:csv.writer(f).writerows(rows)
    with path.with_suffix('.fixed').open('w') as f:csv.writer(f).writerows(frozen)
    print(tape.name,'done',flush=True)

if __name__=='__main__':
    from concurrent.futures import ProcessPoolExecutor
    with ProcessPoolExecutor(3) as pool:
        list(pool.map(audit,sorted(Path(sys.argv[1]).glob('*.txt'))))

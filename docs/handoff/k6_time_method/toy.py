# Toy check: relative renewal equation d = eta + K d with a kernel whose per-node CDFs are only bracketed.
# Compares the true error against (new) signed-CDF x variation bound and (old) mass-error x value-range bound.
import numpy as np, sys
from scipy.stats import gamma
rng=np.random.default_rng(7)
Q=np.arange(-3,4); n=len(Q); J=(-1,0,1)
def probs(q):
    up=0.30-0.04*q; dn=0.30+0.04*q
    if q==3: up=0.0
    if q==-3: dn=0.0
    return {-1:dn,0:1-up-dn,1:up}
P=np.array([[probs(q)[j] for j in J] for q in Q])
shape=np.array([2.0,1.2,6.0]); scale=np.array([3.0,9.0,1.5]); mean=shape*scale
rew=np.array([[0.02*abs(j)-0.001*q*q+0.003 for j in J] for q in Q])
G=-0.03*Q*Q-0.01*abs(Q)
c_f=0.015; tf=500.0; T=1200.0
F=lambda j,t: gamma.cdf(t,shape[j],scale=scale[j])
M=lambda j,t: mean[j]*gamma.cdf(t,shape[j]+1,scale=scale[j])     # int_0^t s f(s) ds
# ---- Poisson equation: b + g*tau = rbar + P b, b[3]=0 (q=0)
tau=P@mean; rbar=(P*rew).sum(1)
A=np.zeros((n+1,n+1)); rhs=np.zeros(n+1)
for i in range(n):
    A[i,i]+=1; A[i,n]=tau[i]; rhs[i]=rbar[i]
    for a,j in enumerate(J):
        if P[i,a]>0: A[i,i+j]-=P[i,a]
A[n,3]=1
sol=np.linalg.solve(A,rhs); b=sol[:n]; g=sol[n]
# ---- reference on a fine lattice
def reference(h,S=200.0):
    L=int(round(S/h)); N=int(round(T/h)); kf=int(round(tf/h))
    grid=np.arange(L+1)*h
    cdf=[F(a,grid) for a in range(3)]; w=[np.diff(c) for c in cdf]
    run=1-np.array([sum(P[i,a]*cdf[a] for a in range(3)) for i in range(n)])   # running prob at lattice lags
    V=np.zeros((N+1,n)); V[0]=G
    Vp=None
    for t in range(1,N+1):
        m=min(t,L)
        lo=V[t-m:t][::-1]                     # V at t-l, l=1..m
        if t-1==kf: first=Vp                  # right limit at the settlement
        else: first=V[t-1]
        hi=np.vstack((first[None,:],V[t-m+1:t][::-1])) if m>1 else first[None,:]   # V at t-(l-1); l=1 uses V[t-1] (implicit term dropped)
        mid=0.5*(lo+hi)
        if t>kf and t-kf<=m:
            l=t-kf                             # cell (lag l-1,l] spans times (kf, kf+1): its lower end reads the right limit
            mid[l-1]=0.5*(Vp+hi[l-1])
        val=np.zeros(n)
        for a,j in enumerate(J):
            u=w[a][:m]@mid                    # per successor state
            for i in range(n):
                if P[i,a]>0: val[i]+=P[i,a]*(u[i+j]+rew[i,a]*cdf[a][m])
        val+=run[:,m]*G
        if t>kf:
            e=t-kf
            if e<=L: val+=run[:,e]*c_f*Q
        V[t]=val
        if t==kf: Vp=V[t]+c_f*Q
    return V,h
# ---- node scheme
def scheme(rho,dt=0.5,seed=1,exact_moments=False):
    r=np.random.default_rng(seed)
    nodes=np.array([0.0]+[0.5*2**k for k in range(10)])     # 0,.5,...,256
    K=len(nodes)-1
    Fn=np.array([F(a,nodes) for a in range(3)]); Fn[:,-1]=1.0
    p=np.diff(Fn,axis=1)                                     # true cell masses (3,K)
    hw=np.zeros((3,K+1))
    for a in range(3):
        for k in range(1,K): hw[a,k]=rho*0.5*min(p[a,k-1],p[a,k])
    delta=hw*r.choice([-1.0,1.0],size=hw.shape)
    Ft=Fn+delta; pt=np.diff(Ft,axis=1)                       # published masses
    N=int(round(T/dt)); nf=int(round(tf/dt))
    D=np.zeros((N+1,n)); Dp=np.zeros(n)
    D[0]=G-b
    E_new=np.zeros((N+1,n)); E_old=np.zeros((N+1,n)); R_new=np.zeros((N+1,n))
    def read(u,upto):                      # d-hat at time u (array over states), linear on the grid, jump at tf
        x=u/dt; i0=int(np.floor(x+1e-12)); fr=x-i0
        if fr<1e-9: 
            return D[i0].copy() if not (i0==nf and u>tf) else Dp.copy()
        lo=D[i0] if i0!=nf else Dp
        return (1-fr)*lo+fr*D[i0+1]
    def window(arr,lo_t,hi_t,plus):        # min,max over grid points covering [lo_t,hi_t]
        i0=int(np.floor(lo_t/dt+1e-12)); i1=int(np.ceil(hi_t/dt-1e-12))
        seg=arr[i0:i1+1]
        mn=seg.min(0); mx=seg.max(0)
        if plus is not None and i0<=nf<i1: mn=np.minimum(mn,plus); mx=np.maximum(mx,plus)
        return mn,mx
    rng_d=np.zeros(n)+0.0
    dmin=D[0].copy(); dmax=D[0].copy()
    for t_i in range(1,N+1):
        t=t_i*dt
        Ft_t=np.array([F(a,t) for a in range(3)]); Mt=np.array([M(a,t) for a in range(3)])
        run=1-P@Ft_t
        base=(P*((rew+np.array([[b[i+j] if 0<=i+j<n else 0 for j in J] for i in range(n)]))*Ft_t+g*(t*Ft_t-Mt))).sum(1)+run*G-g*t-b
        if t>tf: base=base+(1-P@np.array([F(a,t-tf) for a in range(3)]))*c_f*Q
        D[t_i]=D[t_i-1]
        for it in range(4):
            acc=np.zeros(n); Rn=np.zeros(n); En=np.zeros(n); Ro=np.zeros(n); Eo=np.zeros(n)
            for a,j in enumerate(J):
                xs=[];oscs=[];es=[];eo=[];ms=[];hws=[]
                for k in range(1,K+1):
                    lo_s=nodes[k-1]; hi_s=min(nodes[k],t)
                    if lo_s>=t: break
                    part=nodes[k]>=t
                    mass=(Ft_t[a]-Fn[a,k-1]) if part else pt[a,k-1]
                    if part: mass=Ft_t[a]-Ft[a,k-1]           # consistent with published CDF below, exact at t
                    if exact_moments and not part and p[a,k-1]>1e-12:
                        mk=(M(a,nodes[k])-M(a,nodes[k-1]))/max(p[a,k-1],1e-300)
                    else: mk=0.5*(lo_s+hi_s)
                    x=read(t-mk,t_i)
                    mn,mx=window(D,t-hi_s,t-lo_s,Dp)
                    e1=window(E_new,t-hi_s,t-lo_s,None)[1]; e0=window(E_old,t-hi_s,t-lo_s,None)[1]
                    xs.append(x);oscs.append(mx-mn);es.append(e1);eo.append(e0);ms.append(mass);hws.append(0.0 if part else hw[a,k])
                xs=np.array(xs);oscs=np.array(oscs);es=np.array(es);eo=np.array(eo);ms=np.array(ms);hws=np.array(hws)
                y=oscs+es
                contrib=(ms[:,None]*xs).sum(0)
                rn=(hws[:-1,None]*np.abs(xs[:-1]-xs[1:])).sum(0)+(ms[:,None]*oscs).sum(0)+(hws[:-1,None]*np.abs(oscs[:-1]-oscs[1:])).sum(0)
                en=(ms[:,None]*es).sum(0)+(hws[:-1,None]*np.abs(es[:-1]-es[1:])).sum(0)
                bad=hws.copy(); bad[1:]+=hws[:-1]              # |p - p~| per cell
                ro=(ms[:,None]*oscs).sum(0)
                eo_=(ms[:,None]*eo).sum(0)
                for i in range(n):
                    if P[i,a]>0:
                        acc[i]+=P[i,a]*contrib[i+j]; Rn[i]+=P[i,a]*rn[i+j]; En[i]+=P[i,a]*en[i+j]
                        Ro[i]+=P[i,a]*(ro[i+j]+bad.sum()*(dmax-dmin).max()); Eo[i]+=P[i,a]*eo_[i+j]
            D[t_i]=base+acc
            E_new[t_i]=Rn+En; E_old[t_i]=Ro+Eo; R_new[t_i]=Rn
        dmin=np.minimum(dmin,D[t_i]); dmax=np.maximum(dmax,D[t_i])
        if t_i==nf:
            Dp=D[t_i]+c_f*Q; dmin=np.minimum(dmin,Dp); dmax=np.maximum(dmax,Dp)
    tt=np.arange(N+1)*dt
    V=g*tt[:,None]+b[None,:]+D
    return V,E_new,E_old,R_new,D,dt,hw
if __name__=='__main__':
    print('g=%.6f b='%g,np.round(b,4))
    Vr,h=reference(0.025); Vr2,h2=reference(0.05)
    st=int(round(0.5/h)); st2=int(round(0.5/h2))
    ref=Vr[::st]; ref2=Vr2[::st2]
    print('reference self-error (h vs 2h): max %.2e'%np.abs(ref-ref2).max(), ' V(T)=',np.round(ref[-1],4))
    np.save('ref.npy',ref)
    for rho,em in ((0.0,True),(0.0,False),(0.4,False),(0.8,False)):
        V,En,Eo,Rn,D,dt,hw=scheme(rho,exact_moments=em)
        err=np.abs(V-ref)
        ok=(En+2e-4>=err).all()
        print('rho=%.1f exact_cell_means=%s  max CDF half-width %.3f | true err: max %.2e at T %.2e | new bound at T %.2e (max %.2e, valid everywhere: %s) | old bound at T %.2e'%(
            rho,em,hw.max(),err.max(),err[-1].max(),En[-1].max(),En.max(),ok,Eo[-1].max()))
        for name,ti in (('t=100',200),('t=tf+20',1040),('t=tf+200',1400),('t=T',2400)):
            print('    %-9s true %.2e new %.2e old %.2e  per-cycle residual(new) %.2e'%(name,err[ti].max(),En[ti].max(),Eo[ti].max(),Rn[ti].max()))

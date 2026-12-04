# Kernel toy: P(lot at queue position x fills by time v before the order ends), renewal events.
# Compares (B) the node bracket (lower/upper node reads) with (H) collocation in log time + a-posteriori defect bound.
import numpy as np
from scipy.stats import gamma
from numpy.polynomial import chebyshev as C
ps,pl,pe=0.25,0.70,0.05                    # serving trade, leaving event, own-side change (ends the order)
pk=np.array([0.5,0.3,0.2]); X=12           # serving quantity 1..3
Tail=lambda x: pk[x-1:].sum() if x<=3 else 0.0
sh,sc=1.5,0.25                             # inter-event time: Gamma, mean 0.375 s
V=128.0
# ---------- reference: fine uniform grid
def reference(dl=0.005,S=6.0):
    L=int(S/dl); N=int(V/dl); w=np.diff(gamma.cdf(np.arange(L+1)*dl,sh,scale=sc)); Fc=gamma.cdf(np.arange(N+1)*dl,sh,scale=sc)
    A=np.zeros((X+1,N+1))
    for x in range(1,X+1):
        src=ps*Tail(x)*Fc
        inner=np.zeros(N+1)
        for k in (1,2,3):
            if x-k>=1: inner+=ps*pk[k-1]*A[x-k]
        # A = src + w * (inner + pl*A): march in time, midpoint reads
        a=A[x]; g=inner
        gm=np.convolve(0.5*(g[1:]+g[:-1]),w)[:N]           # lag cells read at midpoints
        for t in range(1,N+1):
            m=min(t,L)
            hist=0.5*(a[t-m:t][::-1]+np.concatenate(([a[t-1]],a[t-m+1:t][::-1])))   # own values, first cell uses a[t-1]
            a[t]=src[t]+gm[t-1]+pl*(w[:m]@hist)
    return A,dl
# ---------- (B) node bracket
def bracket(nodes):
    G=len(nodes); F=gamma.cdf(nodes,sh,scale=sc)
    lo=np.zeros((X+1,G)); hi=np.zeros((X+1,G))
    # mass[g,h] = P(remaining time c_g - t falls in [c_h, c_{h+1}))
    mass=np.zeros((G,G))
    for g in range(G):
        for h in range(g):
            mass[g,h]=gamma.cdf(nodes[g]-nodes[h],sh,scale=sc)-gamma.cdf(nodes[g]-nodes[h+1],sh,scale=sc)
    for x in range(1,X+1):
        for g in range(1,G):
            sl=ps*Tail(x)*F[g]; su=sl; own=0.0
            for h in range(g):
                rl=pl*lo[x,h]; ru=pl*hi[x,h+1] if h+1<g else None
                for k in (1,2,3):
                    if x-k>=1: rl+=ps*pk[k-1]*lo[x-k,h]
                sl+=mass[g,h]*rl
                up=0.0
                for k in (1,2,3):
                    if x-k>=1: up+=ps*pk[k-1]*hi[x-k,h+1]
                if h+1<g: su+=mass[g,h]*(up+pl*hi[x,h+1])
                else: su+=mass[g,h]*up; own+=mass[g,h]*pl
            lo[x,g]=sl; hi[x,g]=min(1.0,su/(1-own))
    return lo,hi
# ---------- (H) Chebyshev collocation in s = log(1 + v/v0)
def collocation(Gn,v0=0.2,checks=6,dq=0.001):
    smax=np.log1p(V/v0)
    z=np.cos(np.pi*(np.arange(Gn)+0.5)/Gn)[::-1]            # Chebyshev points in (-1,1)
    s_nodes=(z+1)/2*smax; v_nodes=v0*np.expm1(s_nodes)
    Vand=C.chebvander(z,Gn-1); Vinv=np.linalg.inv(Vand)      # values -> coefficients
    def basis(v):                                            # rows: points, columns: nodal basis functions; zero for v<=0
        s=np.log1p(np.maximum(v,0.0)/v0); zz=2*s/smax-1
        B=C.chebvander(zz,Gn-1)@Vinv
        return B
    def weights(points):                                     # W[p,h] = int_0^{v_p} f(t) basis_h(v_p - t) dt (fine midpoint rule)
        W=np.zeros((len(points),Gn))
        for i,vp in enumerate(points):
            M=max(8,int(np.ceil(min(vp,8.0)/dq)))            # f is negligible past 8 s
            upto=min(vp,8.0); edges=np.linspace(0,upto,M+1); mid=0.5*(edges[1:]+edges[:-1])
            wq=np.diff(gamma.cdf(edges,sh,scale=sc))         # exact cell masses of the time law
            W[i]=wq@basis(vp-mid)
        return W
    W=weights(v_nodes); Fn=gamma.cdf(v_nodes,sh,scale=sc)
    a=np.zeros((X+1,Gn))
    for x in range(1,X+1):
        rhs=ps*Tail(x)*Fn
        for k in (1,2,3):
            if x-k>=1: rhs+=ps*pk[k-1]*(W@a[x-k])
        a[x]=np.linalg.solve(np.eye(Gn)-pl*W,rhs)
    # a-posteriori defect on check points between the nodes (and below the first, above the last)
    cs=np.concatenate([np.linspace(lo_,hi_,checks+2)[1:-1] for lo_,hi_ in zip(np.concatenate(([0.0],s_nodes)),np.concatenate((s_nodes,[smax])))])
    vc=v0*np.expm1(cs); Bc=basis(vc); Wc=weights(vc); Fc=gamma.cdf(vc,sh,scale=sc)
    err=np.zeros(X+1); defect=np.zeros(X+1)
    for x in range(1,X+1):
        rhs=ps*Tail(x)*Fc+pl*(Wc@a[x])
        for k in (1,2,3):
            if x-k>=1: rhs+=ps*pk[k-1]*(Wc@a[x-k])
        defect[x]=np.abs(Bc@a[x]-rhs).max()
        carried=sum(ps*pk[k-1]*err[x-k] for k in (1,2,3) if x-k>=1)
        err[x]=(defect[x]+carried)/(1-pl)
    return a,basis,err,defect,v_nodes
if __name__=='__main__':
    A,dl=reference(); A2,dl2=reference(0.01)
    st=int(round(0.01/dl)); print('reference self-error %.1e'%np.abs(A[:,::st]-A2).max(), ' P(fill) at 128 s, x=1,4,8,12:',np.round(A[[1,4,8,12],-1],4))
    tv=np.arange(A.shape[1])*dl
    for per in (1,2,4):
        nodes=np.concatenate(([0.0],0.25*2**(np.arange(0,9*per+1)/per)))
        lo,hi=bracket(nodes)
        idx=np.round(nodes/dl).astype(int)
        ok=((lo<=A[:,idx]+1e-6)&(A[:,idx]<=hi+1e-6)).all()
        print('(B) bracket, %2d nodes: largest half-width %.3f, middle is off by up to %.3f, truth inside: %s'%(len(nodes)-1,((hi-lo)/2).max(),np.abs((hi+lo)/2-A[:,idx]).max(),ok))
    for Gn in (12,16,24,32):
        a,basis,err,defect,vn=collocation(Gn)
        sel=np.arange(0,A.shape[1],40)
        approx=(basis(tv[sel])@a.T).T
        true=np.abs(approx-A[:,sel]).max()
        print('(H) collocation, %2d nodes: true error %.1e, a-posteriori bound %.1e (largest defect %.1e)'%(Gn,true,err.max(),defect.max()))

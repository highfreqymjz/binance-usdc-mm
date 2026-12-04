# Time-state coupling certificate on the toy semi-Markov chain (same model as toy.py), against the truth.
import sys; sys.path.insert(0,'.')
import numpy as np
from scipy.stats import gamma
import toy
P3=toy.P; n=toy.n; J=toy.J; shape=toy.shape; scale=toy.scale
Pm=np.zeros((n,n))
for i in range(n):
    for a,j in enumerate(J):
        if P3[i,a]>0: Pm[i,i+j]+=P3[i,a]
# ---- 1. meeting under an adversarial schedule: psi_k(a,b) = max over who moves of P(no meeting in k moves)
def meeting(K):
    psi=np.ones((n,n)); np.fill_diagonal(psi,0.0); out=[psi.max()]
    for _ in range(K):
        moveA=np.einsum('ax,xb->ab',Pm,psi)          # a moves to x, b stays; meeting iff x==b (psi[b,b]=0)
        moveB=np.einsum('by,ay->ab',Pm,psi)
        new=np.maximum(moveA,moveB); np.fill_diagonal(new,0.0); psi=new; out.append(psi.max())
    return np.array(out)
# ---- 2. the common no-fill minorant: K_q(ds, stay) >= u(s) ds, u piecewise constant on a grid
dl=0.25; W=160.0; L=int(W/dl); grid=np.arange(L+1)*dl
stay=P3[:,1].min()                                   # least stay mass over the states
pdf=stay*gamma.pdf(grid,shape[1],scale=scale[1])
u=np.minimum(pdf[:-1],pdf[1:])                       # unimodal density: a cell's minimum is at an end
m_u=u.sum()*dl; ubar=u/m_u
def conv_minor(p,q):                                 # minorant of the convolution of two piecewise-constant densities
    c=dl*np.convolve(p,q)                            # value at node k+1 of the exact piecewise-linear convolution
    nodes=np.concatenate(([0.0],c,[0.0]))
    return np.minimum(nodes[:-1],nodes[1:])[:8000]
def shift_tv(v,G):                                   # sup over |g|<=G of 1 - overlap(v, v shifted g); overlap is piecewise linear in g
    worst=0.0; amax=int(np.ceil(G/dl))
    for a in range(0,amax+1):
        ov=np.minimum(v[a:],v[:len(v)-a]).sum()*dl if a<len(v) else 0.0
        worst=max(worst,1-ov)
    return min(1.0,worst)
powers=[None,ubar]
def power(j):
    while len(powers)<=j: powers.append(conv_minor(powers[-1],ubar))
    return powers[j]
# ---- 3. number of no-fill cycles in m steps, from any state
Pres=(Pm-m_u*np.eye(n))/(1-m_u)
def count_law(m):
    law=np.zeros((n,m+1)); law[:,0]=1.0             # law[q,j] = P_q(N=j) after 0 steps
    for _ in range(m):
        new=np.zeros_like(law)
        new[:,1:]+=m_u*law[:,:-1]
        new+=(1-m_u)*(Pres@law)
        law=new
    return law
tail1=lambda G: max(gamma.sf(G,shape[a],scale=scale[a]) for a in range(3))
def chernoff(M,x):                                   # P(sum of M cycle lengths > x), each length's mgf at most the largest of the three
    best=1.0
    for th in np.linspace(0.002,0.105,60):
        mg=max((1-th*scale[a])**(-shape[a]) for a in range(3))
        best=min(best,np.exp(M*np.log(mg)-th*x))
    return best
psi=meeting(1200)
def theta(k,m,G):
    law=count_law(m); taus=np.array([1.0]+[shift_tv(power(j),G) for j in range(1,m+1)])
    T=(law*taus[None,:]).sum(1).max()
    return psi[k]+(k+1)*tail1(G)+T, T
if __name__=='__main__':
    print('no-fill minorant mass m_u=%.3f; meeting: no meeting after 10/20/40/80 moves <= %.3f %.3f %.4f %.5f'%(m_u,psi[10],psi[20],psi[40],psi[80]))
    best=None
    for k in (80,120,160,220,300,400):
        for m in (8,16,24,32,48):
            for G in (60.0,80.0,100.0,120.0):
                th,T=theta(k,m,G)
                if th<1 and (best is None or np.log(th)/(k+2*m+2)<best[0]): best=(np.log(th)/(k+2*m+2),k,m,G,th,T)
    _,k,m,G,th,T=best
    print('best attempt: k=%d moves, m=%d steps, G=%.0f s: failure <= %.3f (meeting %.3f, gap tail %.1e, time merge %.3f); %d cycles per attempt'%(k,m,G,th,psi[k],(k+1)*tail1(G),T,k+2*m+2))
    def cert(uel):
        g=1.0
        for N in range(1,400):
            g=min(g,th**N+2*chernoff(N*(k+2*m+2),uel/2))
        return g
    # ---- truth: expected inventory at the settlement, from each state, by elapsed time (fine lattice)
    toy.rew=np.zeros_like(toy.rew); toy.G=np.zeros(n); toy.c_f=1.0; toy.tf=1.0; toy.T=6001.0
    V,h=toy.reference(0.05,S=160.0)
    for uel in (300,600,1200,2400,3600,6000):
        i=int(round((uel+1.0)/h)); win=int(round(30.0/h))
        blk=V[i-win:i+1]                              # values over a 30 s time window, all states
        osc=blk.max()-blk.min()
        print('elapsed %5d s: true spread of E[inventory at settlement] over states and a 30 s window %.2e; certificate 2*S*gamma = %.2e (gamma %.2e)'%(uel,osc,2*3*cert(uel),cert(uel)))
    for uel in (7200,14400,28800): print('elapsed %5d s: certificate gamma = %.2e'%(uel,cert(uel)))

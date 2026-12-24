from build import *
def fill(r):
 z=np.load(r+'.npz');bt=z['bt'];B=z['B'];tr=z['tr'].tolist();X=z['plans'];L=z['legs'].tolist()
 times=[v[0] for v in tr];limit=min(bt[-1],times[-1])-1
 mid=B[:,:2].mean(1);pre=mid[np.searchsorted(bt,z['tr'][:,0,None]+np.array([0,10,100,1000,5000]),side='right')-1]
 cuts=X[:,0].astype('i8').tolist();arr=B[np.searchsorted(bt,cuts,side='right')-1].tolist();fills=[];start=0
 life=np.full((len(cuts),2),-1,'i8')
 for i,c in enumerate(cuts):
  if i==0 or c>=limit:continue
  ends=[min(limit,cuts[i+1] if i+1<len(cuts) else limit),min(limit,c+1000)]
  life[i]=ends
  j=br(times,c);k=br(times,ends[1])
  if j==k and ends[0]<=ends[1]:continue
  for s,sign in [(0,1),(1,-1)]:
   p0=int(X[i,s+2]);a,b=arr[i][:2]
   for d,dist in enumerate(ds):
    p=p0-sign*dist
    if sign*(p-arr[i][1-s])>=0:continue
    ahead=L[i][s][d][0]
    if sign*(p-arr[i][s])>0:ahead=0
    left=14;res=14
    for h in range(j,br(times,max(ends))):
     t,side,x,n=tr[h]
     if s!=side or not n or sign*(x-p)>0:continue
     if p==x:
      f=min(left,max(0,n-ahead));ahead=max(0,ahead-n)
      g=min(res,n) if left!=res else f
      if f or g:
       fills.append([i,s,d,h,t,p,f,g,0]);left-=f;res-=g
     else:
      g=min(res,n)
      if g:fills.append([i,s,d,h,t,p,0,g,1]);res-=g
     if not (left or res):break
 rows=np.array(fills,dtype='i8');i,s,d,h,t,p,f,g,thru=rows.T
 edges=(pre[h]-p[:,None])*(1-2*s[:,None]);edges[t[:,None]+np.array([0,10,100,1000,5000])>limit]=np.nan
 np.savez_compressed(r+'-fills.npz',life=life,rows=rows,edges=edges,terminal=[limit,mid[br(bt,limit)-1]])
 print(r,len(cuts),len(rows),flush=True)
for r in sys.argv[1:] or runs:fill(r)

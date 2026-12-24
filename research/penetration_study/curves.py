from stats import *
a=np.load('labels.npy')
def curve(z,side,k):
 d=z[:,4].astype(int);y=z[:,6];e=z[:,7];n=len(z)
 t=np.unique(np.r_[0,d]);i=d.argsort();u=d[i];m=np.searchsorted(u,t[:-1],'right');w=n-m
 def sums(g):return g[i][::-1].cumsum()[::-1][m]
 _,ind=np.unique(z[i,0]*1e7+z[i,3],return_index=False,return_inverse=True)
 maxd=np.zeros(ind.max()+1);np.maximum.at(maxd,ind,u)
 spells=len(maxd)-np.searchsorted(np.sort(maxd),t[:-1],'right')
 for l,r,h,sy,sg,b in zip(t[:-1],t[1:],w,sums(y),sums(e+y),spells):
  yield dict(run=k,side=side,u=l,until=r,hits=h,spells=b,p=h/n,move=sy/h,edge=sg/h,mg=sg/n)
rows=[];cond=[]
for side in ['both','bid','ask']:
 for k in (0,8,9,10,11,12):
  z=a if not k else a[a[:,0]==k]
  if side!='both':z=z[z[:,1]==int(side=='ask')]
  r=list(curve(z,side,k));rows+=r;pos=[x for x in r if x['edge']>0]
  print(side,k,len(r),len(pos),max((x['spells'] for x in pos),default=0),max(x['edge'] for x in r),r[0]['edge'])
  for group,mask in [('tight',z[:,7]==.5),('wide',z[:,7]>.5),('open',z[:,9]==0),('ticker',z[:,9]==1),('trade',z[:,9]==2)]:
   sub=z[mask];d=sub[:,4];e=sub[:,7];y=sub[:,6];F=np.minimum(14,d)
   cond.append(dict(run=k,side=side,group=group,n=len(d),hit=(F>0).sum(),p=(F>0).mean(),qty=F.mean(),width=ratio(e@F,F.sum()),edge=ratio((e+y)@F,F.sum()),g=((e+y)*F).mean()))
write('curves.csv',rows);write('conditional.csv',cond)

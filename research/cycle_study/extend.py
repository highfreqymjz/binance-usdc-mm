from pathlib import Path
f=Path('cycle.py');s=f.read_text()
if 'rusttrace' in s:raise Exception('already applied')
s=s.replace(' def run_x',' def run_x').replace(' @lru_cache(None)\n def tail',""" rusttrace=open(P/f'trace{k}','w')
 recovery=open(P/f'marks{k}.csv','w');rc=csv.writer(recovery)
 times=[100,250,500,1000,2000,5000,10000,30000,60000]
 rc.writerow(['run','id','spell','q','lots','initial','ready_lag','ready_move','hop2','hop3']+[str(t) for t in times])
 @lru_cache(None)
 def tail""").replace('  cash=spread=', '  knots=[]\n  cash=spread=').replace('    area+=r*r*(stop-last);','    knots.extend([stop-last,f,sig*px]);area+=r*r*(stop-last);')
s=s.replace('  return second,drift',"""  if r:knots.extend([end-last,0,0])
  print(q,cash,area,r,*knots,file=rusttrace)
  return second,drift""")
s=s.replace('   first=[k,i',"""   if design=='join' and t1+60000<=limit:
    u=br(change,t1);t2=change[u] if u<len(change) else INF
    j=br(change,t2);t3=change[j] if j<len(change) else INF
    ready=cuts[br(seen,mat)-1]
    def delta(end):return q*(mid(end)-mid(t1)) if end<=limit else ''
    rc.writerow([k,i,bid,q,b+h,initial,ready-t1,delta(ready),delta(t2),delta(t3)]+[delta(t1+t) for t in times])
   first=[k,i""")
f.write_text(s)

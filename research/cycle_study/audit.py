from report import *
import subprocess,hashlib
def rust():
 src=P.parent/'binance-usdc-mm/crates/mm-core/src/control/passage'
 e=(src/'exit.rs').read_text();p=(src/'paired.rs').read_text()
 code=e[e.index('#[derive',e.index('use std')):e.index('pub(in crate::control) struct Tape')]+p[p.index('fn exposure('):p.index('// E[min')]
 code=code.replace('pub(super)','pub(crate)')
 code+="""
fn main(){
 let mut count=0;
 for line in std::io::stdin().lines(){
 let s=line.unwrap();let mut v=s.split_whitespace();
 let q:i64=v.next().unwrap().parse().unwrap();
 let cash:f64=v.next().unwrap().parse().unwrap();
 let area:f64=v.next().unwrap().parse().unwrap();
 let left:i64=v.next().unwrap().parse().unwrap();
 let mut b=Block::default();
 while let Some(ms)=v.next(){
 let t=ms.parse().unwrap();let n=v.next().unwrap().parse().unwrap();let price=v.next().unwrap().parse().unwrap();
 b=b.join(Block::leaf(t,n,price)).unwrap();
 }
 let a=b.area(q.abs() as f64);assert_eq!(a,area);
 assert_eq!(b.cash as f64,cash);assert_eq!(b.volume,(q.abs()-left) as i128);
 let x=Exit{area:a*1e-3,proceeds_twice:2*b.cash,..Exit::default()};
 assert_eq!(x.net(q,[1.,1.]),cash-0.5*(area*1e-3));
 assert_eq!(exposure(q,[[0,0];2],[1.,1.]),0.5*(q*q) as f64);
 count+=1;
 }
 println!("Checked {count} cached exit paths");}
"""
 res=subprocess.run(['rustc','--edition=2024','-Awarnings','-O','-','-o',str(P/'check_rust')],input=code,text=True,check=True)
 with open(P/'checks.txt','w') as f:
  for name in ('paired.rs','exit.rs'):print(name,hashlib.sha256((src/name).read_bytes()).hexdigest(),file=f)
  for k in range(8,13):
   subprocess.run([str(P/'check_rust')],stdin=open(P/f'trace{k}'),stdout=f,check=True)
def marks():
 a=[{c:parse(v) for c,v in row.items()} for k in range(8,13) for row in csv.DictReader(open(P/f'marks{k}.csv'))]
 out=[]
 for k in [0,8,9,10,11,12]:
  for g in ('both','long','short'):
   L=[r for r in a if (k==0 or r['run']==k) and (g=='both' or (g=='long' and r['q']>0) or (g=='short' and r['q']<0))]
   v=dict(run=k,side=g,n=len(L),lag50=np.median([r['ready_lag'] for r in L]),lag90=np.quantile([r['ready_lag'] for r in L],.9))
   for c in list(L[0])[5:]:
    if c=='ready_lag':continue
    h=[r for r in L if r[c]!=''];v[c]=sum(r[c] for r in h)/sum(r['lots'] for r in h)
   out.append(v)
 write('recovery.csv',out)
if __name__=='__main__':rust();marks()

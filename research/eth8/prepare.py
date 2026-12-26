"""Trusted local capture adapters. Quotes in decision order, executions on exchange clock."""
import csv, pickle, pathlib, sys, zipfile, hashlib
root=pathlib.Path(sys.argv[1])
out=pathlib.Path(sys.argv[2])
out.mkdir(exist_ok=True)
for source in ('capacity','frozen7'):
 for f in sorted((root/source).glob('*.pkl')):
    B,T,W,D=pickle.load(f.open('rb'))
    assert all(x[0]<=y[0] for x,y in zip(B,B[1:]))
    assert all(x[0]<=y[0] for x,y in zip(T,T[1:]))
    # Reconstruct the exchange timestamp of the known book from its ordered subsequence.
    k=0
    rows=[]
    for t,a,b,A,C,i,n,local in W:
        while tuple(B[k][1:])!=(a,b,A,C): k+=1
        assert t>max(B[k][0],T[n-1][0] if n else 0)*10**6
        rows.append((t,B[k][0],a,b,A,C,i,n))
        k+=1
    assert all(x[0]<=y[0] and x[-1]<=y[-1] for x,y in zip(rows,rows[1:]))
    def write(name,prints):
        with (out/(name+'.txt')).open('w') as g:
            for seq in (B,prints,D,rows):
                print(len(seq),file=g)
                for row in seq:
                    if seq is D:
                        for level in row: print(len(level),*level,file=g)
                    else: print(*row,file=g)
        print(name,len(B),len(prints),len(rows),flush=True)
    write(f.stem,T)
    if source=='frozen7':
        d=f.stem
        z=next(f.parent.glob('ETHUSDC-aggTrades-'+d[:4]+'-'+d[4:]+'*.zip'))
        assert hashlib.sha256(z.read_bytes()).hexdigest()==pathlib.Path(str(z)+'.CHECKSUM').read_text().split()[0]
        with zipfile.ZipFile(z) as arc:
            p=arc.open(arc.namelist()[0]);next(p)
            official=[]
            for line in p:
                seq,px,q,lo,hi,ms,side=line.strip().split(b',')
                if int(ms)>B[-1][0]: break
                official.append((int(ms),int(side==b'true'),round(float(px)*100),round(float(q)*1000)))
            # Only replace execution prints. Never use venue timestamps for learning.
            with (out/(d+'.venue')).open('w') as g:
                print(len(official),file=g)
                for row in official:print(*row,file=g)

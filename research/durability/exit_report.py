from pathlib import Path
import csv,json
root=Path(__file__).parent
rows=list(csv.DictReader((root/'exit.csv').open()))
docs={p.stem:json.loads(p.read_text()) for p in root.glob('*.json')}
with (root/'exit_totals.csv').open('w') as f:
    w=csv.writer(f)
    w.writerow('policy tapes positive gross fee_break_even_bp worst_drop2 depth_levels'.split())
    for k in sorted({r['policy'] for r in rows}):
        a=[r for r in rows if r['policy']==k]
        pnl=sorted(float(r['USDC']) for r in a)
        amount=sum(float(r['exit_turnover'])+docs[r['tape']]['paths'][k]['turnover'] for r in a)
        w.writerow([k,len(a),sum(x>0 for x in pnl),round(sum(pnl),7),round(sum(pnl)*1e4/amount,6) if amount else None,round(sum(pnl[:-2]),7),max(int(r['levels']) for r in a)])
# Finite-scenario stress: for a common all-in proportional charge,
# each tape takes its least favourable net result independently.
def floor_at(groups,rate):
    return sum(min(v-cost*rate for v,cost in g) for g in groups)


with (root/'envelope.csv').open('w') as f:
    w=csv.writer(f)
    w.writerow(['policy','support','tapes','gross_floor','positive_tapes','uniform_fee_capacity_bp'])
    for policy in ['adaptive','wide_mean','wide_first','curve']:
        for support in ['both','through','same']:
            groups=[]
            for tape in sorted({r['tape'] for r in rows}):
                g=[]
                for r in rows:
                    k=r['policy']
                    if r['tape']!=tape or not k.startswith(policy):continue
                    if support!='both' and k[-1]!=str(int(support=='through')):continue
                    amount=docs[tape]['paths'][k]['turnover']+float(r['exit_turnover'])
                    g.append((float(r['USDC']),amount))
                if len(g)!=(8 if support=='both' else 4):
                    raise ValueError('incomplete scenario')
                groups.append(g)
            gross=floor_at(groups,0)
            rate=None
            if gross>0:
                lo=0.
                hi=max(v/c for g in groups for v,c in g if c)
                while lo<(mid:=(lo+hi)/2)<hi:
                    if floor_at(groups,mid)>0:lo=mid
                    else:hi=mid
                rate=round(lo*1e4,6)
            w.writerow([policy,support,len(groups),round(gross,8),sum(min(g)[0]>0 for g in groups),rate])

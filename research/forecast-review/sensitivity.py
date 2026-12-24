from pathlib import Path
import csv,math
base=Path(__file__).parent
with (base/'sensitivity.csv').open('w') as f:
 w=csv.writer(f);w.writerow(['panel','n','original_increment_pct','normalized_increment_pct','high_leverage_n','normalized_delta_ticks2_high','normalized_delta_ticks2_other'])
 for p in sorted(base.glob('trace-*.csv')):
    rows=[{k:float(v) for k,v in r.items()} for r in csv.DictReader(p.open())]
    reference=sum((r['y']-r['m'])**2 for r in rows)
    def gain(r):
        # Uses z_t, never y_t, in the denominator of the forecast.
        d=r['delta']/(1+r['leverage'])
        return d*(2*(r['y']-r['m'])-d)
    stats=[p.stem,len(rows),100*sum(r['gain'] for r in rows)/reference,100*sum(map(gain,rows))/reference,sum(r['leverage']>1 for r in rows),*[sum(gain(r) for r in rows if (r['leverage']>1)==high) for high in [True,False]]]
    print(*[round(x,5) if isinstance(x,float) else x for x in stats]);w.writerow(stats)

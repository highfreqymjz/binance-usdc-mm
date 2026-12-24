"""Walk-forward economic controls with frozen historical widths."""
import json,sys
from pathlib import Path
from itertools import product,groupby
from statistics import mean
from reversal import impact_clusters,scale,displaced
from operating import calibration,read_market,replay


def robust_band(rows):
    # Between consecutive observed penetrations the minimum of all
    # delete-one total surpluses is increasing, so check endpoints only.
    n=0
    total=0
    smallest=float('inf')
    best=0
    pick=None
    for d,group in groupby(sorted(rows,reverse=True),key=lambda x:x[0]):
        for _,c in group:
            n+=1
            total+=c
            smallest=min(c,smallest)
        score=n*d-total-max(0,d-smallest)
        if score>best:
            pick=d
            best=score
    return pick


def diagnostic(rows,d):
    if d is None:
        return None
    costs=[c for depth,c in rows if depth>=d]
    return dict(distance=d,n=len(costs),cost=mean(costs) if costs else None,
                excess=sum(d-c for c in costs))


def run(tapes,limits):
    bands=[]
    wide=[]
    last=None
    for root in map(Path,tapes):
        _,hi=calibration(root)
        books,trades=read_market(root,hi)
        with (root/'stream.jsonl').open() as f:
            if json.loads(next(f))['data']['s']!='ETHUSDC':
                raise ValueError('wrong instrument')
        if last is not None and last>=books[0][0]:
            raise ValueError('overlap')
        last=books[-1][0]
        rows=list(impact_clusters(books,trades))
        if bands:
            # No access to next outcomes in the quote selection.
            distances=dict(initial=bands[0],pooled=mean(bands),adaptive=bands[-1],curve=chosen)
            if chosen is not None:
                wide.append(chosen)
                distances.update(wide_mean=mean(wide),wide_first=wide[0])
            report={'response':{},'paths':{}}
            for name,d in distances.items():
                report['response'][name]=diagnostic(rows,d)
                if d is None:
                    continue
                plan=displaced(books,limits,d)['as_limit']
                for f,l,s in product((0,1),repeat=3):
                    result,_=replay(books,trades,plan,'keep',l,f,s,True)
                    report['paths'][name+f'{f}{l}{s}']=result
            previous=json.loads(Path('impact',root.name+'.json').read_text())
            for key,r in report['paths'].items():
                if key.startswith('adaptive') and r!=previous['paths']['adjusted_keep_'+key[-3:]]:
                    raise ValueError('baseline mismatch '+key)
            Path('durability',root.name+'.json').write_text(json.dumps(report,indent=2))
        delta=scale(books,trades)
        bands.append(delta+mean(c for d,c in rows if d>=delta))
        chosen=robust_band(rows)
        print(root,bands[-1],chosen,flush=True)


if __name__=='__main__':
    limits=json.loads(Path(sys.argv[1]).read_text().splitlines()[0])[1]['contract']['limits']
    run(sys.argv[2:],limits)

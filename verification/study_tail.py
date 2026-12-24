"""Chronological evaluation of marked flow and exchange-time queue labels."""
from pathlib import Path
import argparse
import json
import csv
if __package__:
    from .study_queue import MODELS, KEYS, evaluate, save
    from .matching import latency
    from .study_pressure import run
else:
    from study_queue import MODELS, KEYS, evaluate, save
    from matching import latency
    from study_pressure import run

HORIZONS=(250,1000,5000)
FEATURES=['mark_mean','mark_tail','mark_excess']
TARGETS=KEYS+('excess','move','before')
LAWS=('qty','excess','release_ms')
# Two comparisons using the same rows. No model selection based on test outcomes.
PANEL=dict(**MODELS,marked=MODELS['joint']+FEATURES,volume=MODELS['recent']+FEATURES)


def extract(root,out,clock):
    out.mkdir(parents=True,exist_ok=True)
    if clock:
        timing=latency(root)
        (out/'timing.json').write_text(json.dumps(timing,indent=2))
        if timing['aggregate_id_gaps']:
            raise ValueError('aggregate trade stream is discontinuous')
        bounds=timing['offset_ns']
    else:
        bounds=(0,0)
    for ms in HORIZONS:
        rows,diag=run(root,ms,match_bounds=bounds)
        (out/f'{ms}.json').write_text(json.dumps(diag,indent=2))
        if not rows:
            raise ValueError('no matched labels')
        save(out/f'{ms}.csv',rows)


def load(path,ms):
    with (path/f'{ms}.csv').open() as f:
        for row in csv.DictReader(f):
            # Native labels for scoring, visible labels only for clock comparison.
            r={k:(int(v) if k=='start' else float(v)) if v else None for k,v in row.items()}
            for k in TARGETS+tuple(FEATURES):
                if k in KEYS:
                    r['visible_'+k]=r.pop(k)
                r[k]=r.pop('native_'+k)
            yield r


def study(paths):
    if len(paths)<2 or len({p.resolve() for p in paths})!=len(paths):
        raise ValueError('distinct training and holdout folders required')
    scores=[]
    out=paths[-1]
    for ms in HORIZONS:
        train=[]
        last=None
        for p in paths:
            sample=list(load(p,ms))
            if last is not None and last>=min(r['start'] for r in sample):
                raise ValueError('nonchronological or overlapping captures')
            last=max(r['start'] for r in sample)+ms*1000000
            if p!=out:
                train.extend(sample)
        rows,lines=evaluate(train,sample,ms,out.name,models=PANEL,keys=TARGETS,distributions=LAWS,parents={'volume':'recent'})
        if not rows:
            raise ValueError('insufficient marked observations')
        save(out/f'forecast{ms}.csv',rows)
        scores.extend(lines)
    save(out/'score.csv',scores)


if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('folders',nargs='+',type=Path)
    parser.add_argument('--extract',type=Path)
    parser.add_argument('--clock',action='store_true')
    a=parser.parse_args()
    if a.extract:
        extract(a.extract,a.folders[-1],a.clock)
    else:
        study(a.folders)

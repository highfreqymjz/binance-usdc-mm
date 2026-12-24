"""Counterfactual chronology of potential cuts on one immutable capture.
Counts possible cuts, not actual publication attempts. No synthetic fills.
"""
from pathlib import Path
import json
import sys


def conflicts(frames):
    last = None
    total = old = new = 0
    worst = 0
    for at, writer, excitation in frames:
        if writer < at:
            raise ValueError('writer precedes receipt')
        if last is not None and excitation:
            receipt, advanced = last
            total += 1
            old += advanced > at
            new += receipt > at
            worst = max(worst,advanced-at)
        last = at, writer
    return dict(pairs=total,writer_conflicts=old,receipt_conflicts=new,
                maximum_inversion_ns=worst)


def tape(root):
    with (root/'data/native.tsv').open() as raw,(root/'data/stages.tsv').open() as stages:
        for stage in stages:
            at,_,_,line=next(raw).split('\t',3)
            kind=json.loads(line).get('data',{}).get('e')
            yield int(at),int(stage.split()[0]),kind in ('depthUpdate','aggTrade')


if __name__=='__main__':
    for path in sys.argv[1:]:
        print(path,conflicts(tape(Path(path))))

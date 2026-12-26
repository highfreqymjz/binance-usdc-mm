"""Read current ETHUSDC process status and its recent live decisions on the host.
Run via ssh hft-server 'sudo nice -n 15 python3 -' <verification/live_openings.py
No historical replay, network calls or writes. Counts are observations, not trades.
"""
from pathlib import Path
import collections
import json
import time

def components(target):
    # Accounting components only. Spread stress and scenario floors are
    # diagnostics, not cash, so never subtract them a second time.
    rows = target.get('action_accounts')
    if rows and any(row is not None for row in rows):
        for idx, row in enumerate(rows):
            if row is not None:
                yield idx, (row['centered_cash'], row['terminal_mark'],
                            -row['risk'], -row['hold_score'])
        return
    opening = (target.get('lifecycle') or {}).get('opening')
    if opening:
        yield from zip((2, 6, 8), opening['components'])


def main():
    root = Path('/var/lib/mm/mm')
    status = json.loads((root / 'status.json').read_bytes())
    assert json.loads((root / 'config.json').read_bytes())['binding']['contract']['limits']['symbol'] == 'ETHUSDC'
    op = status['runtime']['operating']
    run = op['run']
    print(time.strftime('%F %T UTC', time.gmtime()), 'age_s', round(time.time()-(root/'status.json').stat().st_mtime, 2))
    print('equity', op['account']['health']['equity_atoms']/1e8, 'cash_delta', run.get('trading_cash_change_18',0)/1e18,
          'position',status['position'],'orders',status['active_orders'],'fills',run.get('fills',0),
          'deadman',status['deadman_armed'],'watchdog',status['runtime']['watchdog_check'],status['halt_reasons'])
    print('bid gaps (s)', {k[8:-3]: round(v/1e9,2) for k,v in run.items() if k.startswith('bid_gap_') and 'class' not in k and v})
    causes = collections.Counter()
    distances = collections.Counter()
    scores = collections.Counter()
    seen = set()
    examples = {}
    worst = 0.
    paths = collections.Counter()
    source = root / 'runlog'
    files = sorted(source.glob('runlog-[0-9]*.ndjson'), reverse=True)
    if files:
        prefix = files[0].name.split('-')[:3]
        for f in files[:60]:
            if f.name.split('-')[:3] != prefix:
                break
            try:
                stream = f.open('rb')
            except FileNotFoundError:
                continue
            with stream:
                for line in stream:
                    if b'"target":{' not in line or b'"action_values"' not in line:
                        continue
                    try:
                        note = json.loads(line)['diagnostic']
                    except (ValueError,KeyError):
                        continue
                    key = (note['engine_sequence'],note['cut_ns'])
                    if key in seen:
                        continue
                    seen.add(key)
                    d = note['target']
                    a = d['action_values']
                    o = (d.get('lifecycle') or {}).get('opening')
                    for j,k in enumerate(d['eligibility']):
                        dist = (1-2*j)*(d['risk'][j]['touch_ticks']-d['price_ticks'][j])
                        causes[k] += 1
                        distances[dist] += 1
                        if o:
                            paths[(o['spells'],str(o['furthest_print']))] += 1
                            if k not in examples:
                                examples[k] = (j,dist,o['reached_price'][j],o['reached_after_arrival'][j],o['possible_fill'][j],o['ahead'][j])
                    for id,parts in components(d):
                        if parts is None or a[id] is None:
                            continue
                        worst = max(worst,abs(sum(parts)-a[id]))
                        label = (id,'+' if a[id]>0 else '-' if a[id]<0 else '0')
                        scores[label]+=1
                        if label not in examples:
                            examples[label] = [round(x,9) for x in [*parts,a[id]]]
    print('cuts',len(seen),'sides',dict(causes),'distance',distances.most_common(6))
    print('spells and furthest print',paths.most_common(3))
    print('scores',scores,'max_abs_delta',worst)
    print('examples',examples)


if __name__ == '__main__':
    main()

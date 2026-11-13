import json, sys
O, q = sys.argv[1], sys.argv[2]
SY = ['BTCUSDC','ETHUSDC','SOLUSDC','XRPUSDC','BNBUSDC','DOGEUSDC']
dims = [('side', lambda k: {1:'买（bid 被成交）',-1:'卖（ask 被成交）'}[k['side']]),
        ('level_ticks', lambda k: {1:'改善 1 档',0:'跟随最优价',-1:'落后 1 档'}[k['level_ticks']]),
        ('spread_ticks', lambda k: {1:'价差 1 档',2:'价差 2 档',3:'价差 ≥3 档'}[k['spread_ticks']]),
        ('imbalance_bin', lambda k: ['本侧薄 (<-0.6)','偏薄 (-0.6..-0.2)','均衡','偏厚 (0.2..0.6)','本侧厚 (>0.6)'][k['imbalance_bin']]),
        ('since_change_bin', lambda k: {None:'未知',0:'<100 ms',1:'100 ms–1 s',2:'1–10 s',3:'≥10 s'}[k.get('since_change_bin')]),
        ('volume_bin', lambda k: {None:'—',0:'< 1 单',1:'1–10 单',2:'10–100 单',3:'≥100 单'}[k.get('volume_bin')])]
data = {s: json.load(open(f'{O}/est-{s}-{q}.json')) for s in SY}
for name, f in dims:
    rows = {}
    for s in SY:
        t = data[s]['from_price']
        for c in t['cells']:
            k = c['key']
            # imbalance is from the bid side; express it from the order's side
            kk = dict(k)
            if name == 'imbalance_bin' and k['side'] < 0:
                kk['imbalance_bin'] = 4 - k['imbalance_bin']
            v = f(kk)
            r = rows.setdefault(v, {}).setdefault(s, [0, [0.0]*3])
            r[0] += c['samples']
            for h in range(3): r[1][h] += c['samples'] * c['horizons'][h]['mean_bp']
    print(f'\n| {name} | ' + ' | '.join(SY) + ' |')
    print('|---|' + '---|'*len(SY))
    for v in rows:
        cells = []
        for s in SY:
            n, m = rows[v].get(s, [0, [0,0,0]])
            cells.append('—' if n == 0 else '%+.2f / %+.2f / %+.2f (%d)' % (m[0]/n, m[1]/n, m[2]/n, n))
        print(f'| {v} | ' + ' | '.join(cells) + ' |')

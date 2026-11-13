import json, sys, glob, os
O = sys.argv[1]
SY = ['BTCUSDC','ETHUSDC','SOLUSDC','XRPUSDC','BNBUSDC','DOGEUSDC']
Q = ['back','estimate','front']
def load(p):
    try: return json.load(open(p))
    except Exception as e: return None
def f(x, d=2, sign=True):
    if x is None: return 'na'
    return ('%+.*f' if sign else '%.*f') % (d, x)
out = []
P = lambda *a: out.append(' '.join(str(x) for x in a))
P('## A. 每笔成交后的价格变动（估计段 04–05 时，相对挂单价，未扣费，bp；跟随最优价、1 档价差，按方向汇总）')
P('')
P('| 品种 | 排队 | 成交样本 | 1 s 均值 | 5 s 均值 | 60 s 均值 | 最差下界(三窗) | 一档价格 bp | 挂单处平均可见量 |')
P('|---|---|---|---|---|---|---|---|---|')
for s in SY:
    for q in Q:
        e = load(f'{O}/est-{s}-{q}.json')
        if not e: continue
        t = e['from_price']
        tick = e['plan']['sampling']['tick']
        # pooled over gate cells of level 0 spread 1: sample-weighted means, worst lower among them
        cells = [c for c in t['gate_cells'] if c['key']['level_ticks']==0 and c['key']['spread_ticks']==1]
        n = sum(c['samples'] for c in cells)
        if n == 0: continue
        m = [sum(c['samples']*c['horizons'][h]['mean_bp'] for c in cells)/n for h in range(3)]
        lows = [c.get('horizons') and min((x['lower_bp'] for x in c['horizons'] if x['lower_bp'] is not None), default=None) for c in cells]
        lows = [x for x in lows if x is not None]
        mid_px = None
        r = e['sampling']
        lq = sum(r['level_quantity_sum'].get(k,0) for k in ('1:0','-1:0'))/max(1,sum(r['level_quantity_count'].get(k,0) for k in ('1:0','-1:0')))
        P(f"| {s} | {q} | {n} | {f(m[0])} | {f(m[1])} | {f(m[2])} | 最好的格子 {f(max(lows) if lows else None)} | | {lq:.4g} |")
P('')
P('## B. 对照段（06 时）四种做法，maker 0，taker 4 bp（输入假设）')
P('')
for fee in [0, 500]:
    P(f'### maker {fee/1000:.1f} bp')
    P('')
    P('| 品种 | 排队 | 做法 | 成交/小时 | 每笔 1 s | 每笔 5 s | 每笔 60 s | 每小时净值 USDC（平仓后） | 盲成交 | 库存占比(0 / |≥4|) | 相对不交易 每小时 | 95% 区间（块长 1/5/10/20 取最宽） |')
    P('|---|---|---|---|---|---|---|---|---|---|---|---|')
    for s in SY:
        d = load(f'{O}/paired-{s}-fee{fee}.json')
        if not d: continue
        r = d['report']
        for st in r['strategies']:
            if st['strategy'] == 'no_trade' and st['queue'] != 'back': continue
            pf = {p['horizon_s']: p for p in st['per_fill']}
            pfs = lambda h: 'na' if pf[h]['net_bp'] is None else '%+.2f±%.2f' % (pf[h]['net_bp'], pf[h]['net_se_bp'] or 0)
            inv = st['inventory_time_share']
            z = inv.get('0', 0.0); big = sum(v for k,v in inv.items() if abs(int(k))>=4)
            pd = [p for p in r['paired'] if p['strategy']==st['strategy'] and p['baseline']=='no_trade' and p['queue']==st['queue']]
            ph = f(pd[0]['per_hour'],3) if pd else '—'
            iv = ('[%+.3f, %+.3f]' % tuple(x*60 for x in pd[0]['bootstrap_95'])) if pd and pd[0]['bootstrap_95'] else '—'
            P(f"| {s} | {st['queue']} | {st['strategy']} | {st['fills_per_hour']:.0f} | {pfs(1.0)} | {pfs(5.0)} | {pfs(60.0)} | {f(st['wealth_after_exit_per_hour'],3)} | {st['blind_fills']} | {z:.2f} / {big:.2f} | {ph} | {iv} |")
    P('')
P('## C. 准入表（场景格子）：估计段下界 > maker 费 + 0.1 bp 且对照段为正的格子数')
P('')
P('| 品种 | 排队 | maker | 有下界的场景格子 | 估计段为正 | 且对照段均值为正 | 且对照段下界为正 | 估计段最好的格子（下界 / 对照段均值 1,5,60 s） |')
P('|---|---|---|---|---|---|---|---|')
for s in SY:
    for q in Q:
        for fee in [0,500]:
            v = load(f'{O}/val-{s}-{q}-fee{fee}.json')
            if not v: continue
            best = v['cells'][0] if v['cells'] else None
            bs = '—'
            if best:
                k = best['key']
                bs = 'side %d lvl %d spr %d imb %d since %s n=%d: %s / %s' % (k['side'],k['level_ticks'],k['spread_ticks'],k['imbalance_bin'],k.get('since_change_bin'),best['estimate_samples'],f(best['estimate_worst_lower_bp']), ','.join(f(x) for x in best['control_mean_bp']) or 'na')
            P(f"| {s} | {q} | {fee/1000:.1f} | {len(v['cells'])} | {v['estimate_positive']} | {v['estimate_and_control_positive']} | {v['estimate_and_control_lower_positive']} | {bs} |")
P('')
print('\n'.join(out))

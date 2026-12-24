"""Produce the audit tables solely from saved holdout rows."""
import csv,json,sys
from pathlib import Path
base=Path(__file__).parent
out=base/sys.argv[1]
def records(file):
    with (out/file).open() as f:
        return list(csv.DictReader(f))
def num(x,places=4):
    return '—' if x in (None,'') else f'{float(x):.{places}f}'
lines=['# SOLUSDC 独立样本结果','', '增量为误差下降百分比，负值为恶化。空白分母或不可识别结果以 — 表示。完整数据和时钟定义见 README.md。']
def table(names,rows):
    lines.extend(['','| '+' | '.join(names)+' |','|'+'---|'*len(names)])
    lines.extend('| '+' | '.join(map(str,row))+' |' for row in rows)
    lines.append('')
effects=records('effects.csv')
delta=records('increment.csv')
scores=records('score.csv')
if (out/'timing.json').exists():
    data=json.loads((out/'timing.json').read_text())
    lines+=['## 消息时间','',f"对时偏移敏感性区间为 {data['offset_ns'][0]/1e6:.3f} 至 {data['offset_ns'][1]/1e6:.3f} 毫秒。共 {data['trade_count']} 条聚合成交，编号不连续处 {len(data['aggregate_id_gaps'])} 个。"]
    table(['消息','耗时 ms','中位数','95%','最大值'],[[k,j,*[num(v[q],3) for q in ('50','95','100')]] for k,c in data['ms'].items() for j,v in c.items()])
lines+=['## 成交归属与穿透','', '可见、删早、撮合三列分别按本地可见时刻、排除起点前撮合、按交易所撮合时间双端归属。时间敏感性区间另列。']
table(['ms','侧','窗口','触及可见','触及删早','触及撮合','穿透可见','穿透删早','穿透撮合','下界','上界','达到两队'],
 [[r['ms'],r['side'],*[num(r[k],0) for k in ('n','visible_touch','fresh_touch','touch','visible_cross','fresh_cross','cross','native_lower_cross','native_upper_cross','full')]] for r in effects])
table(['ms','原价成交 SOL','删早 SOL','补回 SOL','超额 SOL','最大窗口占超额 %'],
 [[r['ms'],*[num(r[k],2) for k in ('total_volume','stale_volume','late_volume','excess_volume')],num(100*float(r['largest_excess_share']),2) if r['largest_excess_share'] else '—'] for r in effects if r['side']=='both'])
for ms in ('250','1000','5000'):
    lines+=['## '+ms+' ms','', '前三列增量分别是盘口相对历史、近期事件相对盘口、Hawkes 相对近期事件。随后比较在 Hawkes 上加成交量、在成交量上加 Hawkes。最右列为最后一项的逐分钟剔除范围。']
    rows=[]
    for r in scores:
        if r['side']!='both' or r['ms']!=ms: continue
        k=r['target']
        for criterion in ['mse','crps']:
            if criterion=='crps' and not r['marked_crps']: continue
            d=next(x for x in delta if x['ms']==ms and x['target']==k and x['criterion']==criterion and x['add']=='marked' and x['prior']=='volume') if k not in ('before','move') else None
            suffix='_gain' if criterion=='mse' else '_crps_gain'
            rows.append([k+' '+criterion,r['n'],*[num(r[m+suffix],3) for m in ('book','recent','joint','marked')],num(d['gain'],3) if d else '—', (num(d['low'],3)+' 至 '+num(d['high'],3)) if d else '—'])
    table(['目标','样本','盘口','近期','Hawkes','再加量','有量再加 Hawkes','删分钟范围'],rows)
    table(['目标','实际均值','联合预测均值','近期 AUC','联合 AUC','联合均方误差'],
          [[r['target'],*[num(r[k],6) for k in ('actual','marked_mean','recent_auc','marked_auc','marked_loss')]] for r in scores if r['side']=='both' and r['ms']==ms])
lines+=['## 穿透条件及高活跃组','', '不利位移为正表示损失。后两列是原价位触及条件下的量加权价格优势，正值有利，样本范围与穿透条件不同。']
table(['ms','侧','穿透数','不利 tick','穿透前','穿透后','同毫秒下界','同毫秒上界','高活跃','其余'],
 [[r['ms'],r['side'],num(r['cross'],0),*[num(r[k],3) for k in ('adverse','before','post','native_post_lo','native_post_hi','active_edge','quiet_edge')]] for r in effects])
lines+=['## 成交时间口径对分组的影响','', '高活跃与其余组均为同价普通成交量加权。穿透优势为穿透窗口等权。最后一列为穿透与盘口更新同毫秒的占比。']
table(['ms','侧','可见高活跃','可见其余','撮合高活跃','撮合其余','穿透优势','同毫秒比例'],
 [[r['ms'],r['side'],*[num(r[k],3) for k in ('active_visible_edge','quiet_visible_edge','active_edge','quiet_edge','native_edge_native','native_tied')]] for r in effects])
lines+=['## 与无条件历史比较','', '联合模型相对历史分侧均值的均方误差下降百分比。']
table(['ms','目标','改善 %'],[[r['ms'],r['target'],num(100*(1-float(r['marked_loss'])/float(r['history_loss'])),3)] for r in scores if r['side']=='both' and r['history_loss'] and float(r['history_loss'])>0])
if (out/'release.json').exists():
    lines+=['## 全程同价换手','', '时间单位秒。若尚有删失，不能把下界当作平均消化时间。排位均为公开情景，未观测私人订单。']
    table(['侧与排位','起点','完成','删失','均值下界','均值上界','中位数下界','中位数上界'],
     [[key,t['n'],t['events'],t['censored'],*[num(t[k]/1000,3) if t[k]!=None else '—' for k in ('mean_lower_ms','mean_upper_ms','median_lower_ms','median_upper_ms')]] for key,t in json.loads((out/'release.json').read_text()).items()])
(out/'report.md').write_text('\n'.join(lines)+'\n')

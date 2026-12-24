from pathlib import Path
import json
def load(name): return json.loads(Path(name+'.json').read_text())
t,s,a,pipe=map(load,['test','scores','attribution','pipeline'])
p=s['scores']
timing=s['timing']
R=a['reverse']
def improvement(old,new): return ('%.3f%%'%(100*(1-new/old))) if old else '不可定义'
report=f'''# SOLUSDC 公开事件研究和生产决策变更

## 数据与因果约束

东京时间记录采用 UTC。开始为 {Path("new/started").read_text().strip()}，结束为 {Path("new/finished").read_text().strip()}。计划连续采集 20 分钟。采集器为原研究可执行文件，SHA-256 为 01fa88ab20f950ea6ef7f7536aca8b24bba0e0077620471e9d975226a17c6647。没有运行交易程序。研究记录 {sum(1 for _ in open("new/wire10.tsv"))} 条，聚合成交 {timing['trade_count']} 条，聚合编号缺口 {len(timing['aggregate_id_gaps'])}。研究进程退出状态 {Path("new/exit").read_text().strip()}。模型安装 {pipe['model_installs']} 次，参数安装 {pipe['parameter_installs']} 次，学习器重同步 {pipe['resynchronizations']} 次，最长积压 {pipe['max_backlog_ms']:.3f} ms。

旧东京样本 train.csv 是冻结的条件分布训练集。新数据只在时间顺序中更新当时可见的 Hawkes 状态及历史频数。研究协议在本轮采集进行中、查看新场次结果之前固定。没有从新场次挑选期限。后处理按当时可见信息恢复预测，未在每个起点在线登记动作。BBO 任一价格首次改变即停，起点和终点不共享未来标签。重叠的反向量研究、同一区间的双侧结果和同毫秒消息不能视为独立试验。

共 {t['price_changes']} 次变价，{t['scored']} 个有模型的相邻区间，{sum(t['counts']):.0f} 个通道计数，完整排除记录为 {t['excluded']}。事件计数复合评分相对历史均值提升 {t['gain_per_mark']:.6f} nats/计数。计入无事件区间的积分。相同包内的多通道计数不是独立成交流。评分无法独立识别自激效应。

事后以对时探针交集和研究可见时钟偏差范围构造偏移包络 {timing['offset_ns']} ns。聚合成交撮合到本地研究读入的时间差含时钟偏移，中位数 {timing['ms']['aggTrade']['total']['50']:.3f} ms。只用撮合毫秒完整早于决策但尚未收到的同向聚合成交标记未发布量。{s['n']} 个侧别起点中 {s['hidden']} 个有这类成交。变价无法确认晚于决策的 {t['stale_sides']} 个侧别仍计入预测，保守可用成交集合为空。明确晚于决策的区间时长最短、中位、P95、最大值依次为 {t['elapsed_ms']} ms。

## 预测增量

book 为队列、对侧深度和价差。flow 加双侧 Hawkes 速率。tail 再加已可见的成交量分布特征。visible 含盘口、尾部、消息年龄与静默时间。joint 在 visible 上加入双侧 Hawkes 速率。每侧单独使用旧场次经验秩距离计算同一联合分布。金额未转化为私人收益。Brier 衡量二元事件概率，CRPS 衡量数量分布。表中各项越低越好。

|方法|未发布 Brier|未发布量 CRPS|触及 Brier|严格穿透 Brier|含同毫秒穿透 Brier|超额量 CRPS|
|---|---:|---:|---:|---:|---:|---:|
'''
fields=['hidden_brier','pending_crps','touch_brier','strict_brier','inclusive_brier','excess_crps']
for name,r in p.items():
    report+='|'+name+'|'+'|'.join(f'{r[k]:.6f}' for k in fields)+'|\n'
for title,old,new in [('盘口加入速率','book','flow'),('速率再加尾部','flow','tail'),('尾部再加时钟','tail','joint'),('控制盘口尾部时钟后加入速率','visible','joint')]:
    report+='|'+title+'|'+'|'.join(improvement(p[old][k],p[new][k]) for k in fields)+'|\n'
report+='''
增量按 1−新损失/旧损失计算。负数表示退化。特征消融也改变了经验权重，无法解释成因果作用。未发布量为事后公开标签，仅衡量条件估计，生产尚未重建潜在撮合过程。

## 价格选择与成交量

触及为原价有普通成交。穿透要求原价累计普通成交量大于起始显示量。严格口径排除终点同毫秒，包含口径计入。这是两个不同的公开事件集合。侧别 0 为卖单，1 为买单。毛差额为初始半价差减去该侧不利中价位移，单位为 tick。

|事件|分组|事件数 / 起点|半价差|不利位移|毛差额|相对该组无条件报价的选择差|
|---|---|---:|---:|---:|---:|---:|
'''
for k in ['touch','strict','inclusive']:
    for label,r in a[k].items():
        report+=f"|{k}|{label}|{r['events']} / {r['n']}|"+'|'.join(f'{r[x]:.6f}' if x in r else '未知' for x in ['half','adverse','gross','selection'])+'|\n'
report+='''
delayed 和 no_delayed 由事后标签区分，仅用于诊断。positive 按联合预测大于零分组。下面比较同一起点上的公开目标 Y，即事件指示量乘以毛差额。分离预测为 P(事件) E[毛差额]，联合预测为 E[Y]。零预测用于防止把学习噪声误当成优势。误差单位为 tick²。正分组累计值不考虑资金、报价数量、私人排位、费用和对冲，不能当作账户收益。

|事件|零预测 MSE|边际相乘 MSE|联合 MSE|联合相对乘积改善|加入 Hawkes 改善|正分组起点|其中事件|正分组毛差额合计|全体合计|
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
'''
for k in ['touch','strict','inclusive']:
    x=p['joint'][k]
    report+=f"|{k}|{x['zero_mse']:.7f}|{x['independent_mse']:.7f}|{x['mse']:.7f}|{improvement(x['independent_mse'],x['mse'])}|{improvement(p['visible'][k]['mse'],x['mse'])}|{x['positive']}|{x['positive_events']}|{x['signed_sum']}|{x['all_sum']}|\n"
report+='\n## 反向流动性和库存\n\n'
if R:
    report+=f"""含终点同毫秒穿透后，在终点对侧价格累计严格晚于可见终点和原撮合终点的普通成交量。目标为该侧显示量加前段超额消耗量。{R['n']} 段可观察，达到目标 {R['observed']}，右删失 {R['n']-R['observed']}，缺少后续观察 {s['reverse_missing']}。Kaplan–Meier 描述性中位数 {R['median_ms']} ms，截断到最大观察时长 {R['end_ms']:.3f} ms 的限制均值为 {R['restricted_mean_ms']:.3f} ms，终端未完成概率估计 {R['end_survival']:.4f}。未验证独立删失。原价离开盘口后仍可能再次出现，未模拟撤单和重挂。不能解释为真实库存归零时间。\n"""
report+='''
## 实现覆盖与审查边界

工作树基于 1a589f0b4d52c0f87cae27212928b7c1de70d9d0，含前序未提交的研究改动。decision.patch 相对于本轮开始前的八个 Rust 文件。source 下是变更后的源文件节选。生产目标按实测延迟分支计算预计深度，逐标记截断队前量和拟挂量，按同标记中价变化计算机会分数。对原单取可行排位的逐标记包络。改价和新开仓读取该分数。按最终拟挂量限制对侧当代服务，收缩后复核。发送前复验按已签余量计算。模型支持期来自已有模型，采集时长只控制研究结束。

生产分数是同事件公开压力的条件贡献。上述研究使用下一次变价的公开标签，未执行生产报价策略。两者不是同一估计量。尚无私人全路径收益、未报告撮合完整后验、真实退出成本或生产延迟验证。缺乏标记支持可能令新开仓覆盖下降。旧诊断与序列化数据兼容性未验证。

## 关键审查结果

严格穿透 31 次，合计 +0.5 tick。包含口径增加 90 次，增加的样本合计 −24 tick，均值 −0.26667 tick。两者之差是样本构成变化，不能解释为延迟造成的真实损失。公开聚合成交 E−T 中位数 150 ms，最优报价 E−T 中位数 0 ms，两者用交易所字段直接相减。不能把这一观测结果写入固定交易期限。

相对零预测，联合模型对触及、严格穿透和包含口径的 MSE 改善分别约 0.563%、0.023%、1.789%。相对于只用盘口，加入两侧速率后分别改善 10.143%、4.176%、3.633%。控制更多变量后速率增益接近零或为负。各模型和终点均完整列出，没有按结果选择一个期限。只有 31 个严格穿透事件，无法建立稳定盈利结论。

模型报告第一次出现已安装状态为 7.656 秒，最高两档，13 次批量拟合中单次最大 174.447 秒。生产控制安装为 0。未验证生产链路耗时和报价覆盖率。

本地 Rust 核心 131 项、连接器库 38 项、订单竞态 2 项和 Python 66 项通过。Linux 交叉编译通过。东京首次单测暴露两通道分离拟合出现边界饱和。批量似然在实际特征上要求浮点背景强度严格位于零与通道上界之间，失败沿原线搜索缩步，不修改原测试断言。东京重新执行核心 131 项和竞态 2 项全部通过。测试包仅在独立临时目录执行。公开采集在修正前结束，未重新采集。采集器与研究程序退出均为 0，远端目录确认退出后本地残留 SSH 已手动关闭。

## 复核方式

在解压目录执行以下命令。依赖 Python 和 NumPy。train.csv 已包含旧场次公开训练数据。完整新场次采集包保留原摘要。

```sh
(cd new && shasum -a 256 -c SHA256SUMS && tar xzf capture.tar.gz)
bash evaluate.sh
python3 -B make_report.py
```

## 文献与机构资料

- [Albers 等，2025 年 Binance 实单实验](https://arxiv.org/abs/2502.18625)
- [Queuing and inventories in limit order markets，Journal of Financial Markets，2025](https://www.sciencedirect.com/science/article/pii/S1386418125000229)
- [Danait 等，2026 年 FIFO 部分识别预印本](https://arxiv.org/abs/2609.13597)
- [Chávez Casillas 和 Gan，2026 年状态依赖 Hawkes 定量预印本](https://arxiv.org/abs/2610.31903)
- [Optiver 对交易模型、预期价值与逆向选择的讨论](https://prod-www.optiver.com/in-exchange/where-ai-trading-models-work-and-where-they-still-fall-short/)
'''
Path('研究报告.md').write_text(report)

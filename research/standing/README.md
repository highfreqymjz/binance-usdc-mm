# ETHUSDC 双侧预置与连续经营

研究目录，在此运行。沿用 ../cycle_study/originsN、../penetration_study/inputN、../causal_joint/cN.npz 及 ../coreN 公开流。各自构造方法见同级研究 README。五轮均为旧样本。没有真实报单。plan.md 是初始规格，后加 early、fast、wait、depth 和 bound 属诊断性检查。

```sh
for k in 8 9 10 11 12; do python3 -B test.py "$k" && python3 -B depth/test.py "$k" || exit 1; done
python3 -B report.py && python3 -B audit.py
(cd depth && python3 -B ../report.py && python3 -B ../audit.py)
```

按本地 done 推进。时钟上界按前缀探针，成交严格在上界之后、变价毫秒之前，限同价同侧普通量。排队用切点末深度，切点恰有更新取该毫秒及此前相邻快照最大深度，仅用于填单标签。depth 副本固定下单时可见深度。两者均无额外通信时延。末尾到两流共同覆盖的最后完整毫秒。未来生成的 stop 只用于结算、同代识别和确认时间，不能据其长短挑订单。未建模离开 BBO 的真实撤单滞后、扫穿、撤单推进及自身影响。

- matchN / pairs 先复用前轮可见深度入口，双侧各14，T1 后净额非零进入汇总。reset 在 T1 退役，双流确认后重挂。keep 仅对满额单侧且反向代跨 T1 的样本续挂直至其自身变价，T1 同毫秒不计。refresh 在确认仍同代时按剩余量即时重排。其余同 reset。H=0 到录制末。这里是按事件边界截断的诊断，不能在交易所瞬撤。
- earlyN / first 独立入口按指定深度，从首个有穿透的成交直接填满14且在 T1 之前开始。首条成交处理完成与 ticker 越过成交毫秒取晚者为触发。反向代还在时 atomic 在切点重排剩余，cancel 等双流越过撤单切点或先变价后重挂，keep 保留。bound 对同一旧代的两条累计成交曲线逐时取大，模拟旧队前量在重排切点至多等于新队前量，属于一致性敏感性测试，非收益界。均在后续各本侧代确认后重挂余量。old 字段是第一次接续之前的成交量，未按60秒截断。changed 按时间、毛值或面积任一变化。60 秒均值含未完成按60秒，到末尾均值按各自可观察时长截断。两个配对表中样本重叠，金额不可当账户收益。
- accountN / accounts 每轮空仓起，按共同起点尝试在缺失侧挂14，已确认库存加该方向所有未结订单全成仍须在 cap 内。common 任一变价双边退役，keep 只在本侧变价退役。atomic/cancel 当代结算使绝对库存增加且有减仓侧同代单时即时重排或撤后等确认。fast/wait 在每个侧别发单起点首个有穿透的成交可确认后的下一个共同决策点尝试处理另一侧一次。未结代即使已满也冻结额度直至确认。posts 不含即时替换，cancels 是主动处理数。closed 包含穿零，meanClosed 只统计已结束的非零段。各轮终端按中价独立标记，不跨轮对冲。
- fillsN 为账户逐笔代理，trade 从0开始计 aggTrade，side 0买1卖。audit.py 重读原流复算每笔唯一性、现金、换手、峰值约束和平方积分。audit.csv 中 buy/sell 是正支出与收入，crossMark 是按末档对手价标记的总毛值，spread 为成交与同毫秒末中价之差，drift 为余项。原始金额及 audit 用 tick·手，乘 1e-5 为 USDC。accounts 和 pairs 汇总金额为 USDC，fee05 与 risk01 分别单扣换手0.5bp、每手²秒0.005 tick·手。run=0 合并。风险面积均按成交毫秒累计，单位手²秒。first 的 tickPerLot 分母为14乘样本数。

# ETHUSDC 多档穿透、补充与退出

14 份旧录制，探索性结果，未做多重比较校正。仅 ETHUSDC，Maker 零费，不加通信延迟，风险面积单列，未计资金费和冲击。生产仓库未写入。需要相邻录制目录和 binance-usdc-mm/verification、Python 3 与 NumPy。在本目录依次执行

```sh
for f in build fills report sum check exitcheck exsum long confirm closed closedsum; do python3 -B "$f.py" || exit 1; done
```

## 数据及决策

build.py 校验原始快照、重叠首包、pu 继承、逐次重建后的最高买最低卖和更新号、聚合成交编号连续。audit.csv 计桥接后的增量深度更新。以当时可见的更新号较新者取最优价，深档用已收绝对数量，初始覆盖内缺档视作零，不推断覆盖外数量。tickerAhead 标记有更新号差异的决策。按每次深度更新处理完成时的时钟探针前缀上界切点，不加额外延迟。滚动1秒、250ms方向特征以该深度交易时间回看，相对当时已见的最新中价。每手0.001 ETH，每 tick 0.01 USDC/ETH。

候选报价为本侧最优价向外偏移 d 个 tick，固定14手，每次深度更新重排。距离是价格格数，含空档。以切点盘口检查被动性，跨过对手视作未接纳且保留在机会分母。按可见深度排队，改善当前最优价时队前为0。不计未知撤单推进。入场切点毫秒之后至下一切点含当毫秒，或固定1000ms。sweep=0 仅同价 nq，1 遇到更差的同向成交认为前排耗尽，该笔最多分配其普通量，仍以挂价计价。两种代理非严格边界。无私人确认，无法识别实际排位、同毫秒内顺序和市场冲击。

stats_all.csv 的 life=0/1 对应上述两种寿命。排除起始1秒及终点不足6秒的起点。hits 为正成交侧别起点，pct 为百分数，unique 是不同公开成交记录数之和。now 与 ms 列按实际代理成交时刻至指定毫秒末中价相对成交价格的方向收益，按手加权，单位 tick；recovery 为1秒减10ms。候选跨层级与固定1秒窗口重叠，不得相加。all/early/last 为合并、前12份及core13/14。未合并 stats.csv 保存的是分子，须除以 lots。空单元 nan 表示无成交。
 
## 特征

每个挂价向外含自身5个固定格点。plus 为该价格带本次深度数量减上次加上这段已收到同方向普通成交量严格为正。other 为其余。hitPlus 另要求普通成交量为正。shock 为近1秒相对于被动方向不利至少5tick。pause 再要求最近250ms不再恶化。recover 为 pause 且 plus，pauseOther 为 pause 其余。support.csv 检查 recover 有多少真正见到服务。空档与有量分别为 empty 和 occupied。
 
long.py / confirmed.csv 为后续诊断。仅选已见严格更晚成交消息的最近深度截面，距当前不超过1秒，向前取至少1秒且最接近的历史深度截面，在当前挂价的同一价格带统计两截面间普通成交。所有条件均要求有普通成交，stable 额外要求展示量至少恢复到原水平且 pause。plus 只说明估计净新增为正，不代表展示量完全恢复，更不能识别具体新增与撤单先后。earlier/later 划分同上。

## 账户

accounts_all.csv 每次深度更新独立重报，允许每侧1张14手，库存上限28手，非空仓的减仓侧挂最优价，允许穿越零点，增险侧按信号。以理想即时成交反馈更新库存。ledger.csv 一条交易在一条账户路径中至多使用一次。check.py 复核代理量、价格、现金、期末盯市、库存和风险。paired 为FIFO已配对收入，open 是余额盯市损益，total 是二者之和，单位 USDC。area 单位手²秒，residual 是各轮末绝对手数之和。cycles 为 FIFO 配对片段数。wins 统计正收益录制数，withoutBest 删除最佳一轮。无交易时零收益。

exit_all.csv 与 closed_exit_all.csv 为额外退出检验，分别用即时与已封口补充。plus 是冲击放缓且净补充，other 是放缓但净补充非正。matched 复用同入场比较，serial 锁至退出深度代结束才重开，不重用服务。等待从入场最后一笔起算，最早下一深度切点退出，exitDist 是每次新报相对当时反向最优价向外偏移。按余量减仓，可能小于实际最小名义额。未平按样本末中价。grossUSDC 只对 serial 可按账户解读。perLot 为每入场手 tick，avgTime 单位秒，含末端截断。3-10 是重叠的3/5/10 tick 探针汇总。exit.csv 与 closed_exit.csv 的 gross 原始单位为 tick·手。

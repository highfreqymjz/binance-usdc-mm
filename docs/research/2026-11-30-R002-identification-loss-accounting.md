# R-002 — 识别预算的共同财富归属与结算完整性

基线：12f38e6b8981d022ac16185186c99281f85dbde4（生产源码为 4aa6d7c7 / #395）。日期 2026-11-30。
状态：重叠财富差反例及结算门缺项已确认；候选单一识别 episode 的数学定义已确定，预算口径变更须维护者明确批准；实机可达性及影响 NotVerified。本记录非规范性，不修改生产代码、授权或 FINAL_SYSTEM_DESIGN。接续 R-001（其现场数据仍缺），关联 #111/#262/#239。

## 研究选择及合同
FINAL_SYSTEM_DESIGN §§7.1/7.2/11：真实金融事实恰好入账一次；资本中性；E_ref 固定于授权首个完整核账切面；独立识别损失/资金、退出及停止条件。RiskMandate (risk.rs:86,107–117) 每一合法最小量 Post 预留退出成本，不能扩大授权；Safety::consumed_loss 不由利润或健康更新补充。现有逐订单 experiment charge 明确累加非负损失，但合同没有明确规定重叠库存的损失分摊方式。不能擅自将累计已消耗损失改成整个授权净亏损或改成可被盈利补充的额度。
实机证据仅来自 #376/#392/#395 的提交说明：曾有 0.07 SOL 成交/保护退出，另一次持 0.07 SOL 时约78个未成交周期占用4.6/5 USDC（预留，不是实亏），#392 已修复这类终态未成交的释放。未取得当前 WAL/账户明细，不能断言后续实际发生重复计费或漏费。R-001 的数量统计与本题独立。

## 源码链
- engine.rs:4023–4075 按每个最小合法量 Post 独立预留 exit reserve ratio*notional + Maker/Taker 费用；同侧只容一个活动义务，但已成交终态订单并不阻止继续发另一张。这里的压力储备不是经证明的绝对最坏路径损失，保留独立硬风险，不扩大风险。
- engine.rs:4180–4207 提交时存 (command.id, 当前整个账户 trading_wealth)，不是该订单的专属财富。
- engine.rs:5594–5670：零成交终态按零 charge 释放；其余只看 ledger.position==0、无 active order、当前存在 Mark，再筛各 command 非未决（甚至允许 command 缺失）。每个周期以其 start 减共同终点 wealth 取正部，各自 charge_experiment。apply_inner:5551–5587 和 apply_decision:4267 调用结算。
- safety.rs:274–348：按所有 reservations 求和；consumed_experiment += loss；experiment_charges 以 id 幂等但不解决不同 id 的同一损失。已查这一路无回收，需全仓消费者验证后才删历史。
- ledger.rs:478–518 已提供资本中性 trading_wealth 和 10^-18 精确财富。private.rs:168–190 TRADE_LITE fee=None；orders.rs:110–136 满额可令 order terminal，不要求 fee；engine.rs:7592–7657 先 Ledger trade 再订单 close，随后 settlement；ledger.rs:273–317 迟到费用能补记现金而不重复 position。settle_identification 没有显式 missing_fees / 完整核账 / 全体 pending 和 unsettled terminal 检查；相比之下 engine.rs:5054–5063 session_settled、5076–5091 capture_operating_boundary 有更强结算事实。缺项是真实代码事实，实际所有 connector 帧排列是否能到达漏费反例尚需最小事件序列或真实 WAL 验证，不声称已有实机漏费。
- engine.rs:1726–1747 总亏损另以 inception trading wealth 的负部 ratchet，授权起点问题独立；本研究不改该逻辑。

## 数学推导
用合约乘数吸收到 Q 中，W=C_trade+qM，外部转账剔除。对真实成交有 ΔC=-M_exec Δq-fee+funding+other trading cash。任意相邻状态：ΔW=q_old ΔM+(M_new-M_exec)Δq-fee+funding+other cash。时间段财富差可加；同一现金/Mark 变动不能因命令数重复归属。
设同一隔离的识别库存生命周期 [t0,T]，t_i 为各成交识别单的准备时刻，且均在 T 结算；首笔有成交的准备锚 t0 为真实 episode 起点（此前无别的暴露或交易现金）。
现行 C_old=sum_i max(0,W(t_i)-W(T))。候选 C_ep=max(0,W(t0)-W(T))。
C_old-C_ep=sum_{i>0} max(0,W(t_i)-W(T)) >=0；若任一后续起点财富大于终点则严格 >0。共同终点导致重复包含后段财富变化。逐 command id 幂等不能修复此数学问题。此比较针对共同起点/终点、已完整结算且隔离的 episode；不保证所有实际历史路径旧计费总是上界（费用未成熟、混合经营、边界重叠可反向）。
不相交 episode 的有符号 ΔW 可望远镜相加；各 episode 正部亏损累计不会由之后盈利冲回。整个授权净损失 max(0,-sum ΔW) 不等于 sum max(0,-ΔW)；也不同于起点最大损失 sup_t(W0-Wt)^+ 或峰值最大回撤 sup_{s<=t}(Ws-Wt)^+。不得悄悄更换授权口径。
独立订单损失分配不唯一：一次 Maker buy 与后续 sell 共用库存，平仓损益可按 FIFO、其他 lot matching 或风险贡献分配，但各有政策含义；单账户唯一财富不依赖这些人为标记。本项目现有单账户、单标的、双边单档，优先研究共同 episode，不造第二账本。

## 最小实验（实际执行 Python Decimal / 整数穷举，非市场模拟）
```python
from decimal import Decimal as D
from itertools import product
q,b,s,f=D('.07'),D('72'),D('71.90'),D('.0002')
w0=D(0); w1=-q*b*f; w2=q*(s-b)-q*(b+s)*f
p=lambda x:max(D(0),x)
print(w1,w2,p(w0-w2)+p(w1-w2),p(w0-w2))
for n in range(2,7):
    count=fail=0
    for w in product(range(-2,3),repeat=n):
        end=w[-1]; starts=(0,)+w[:-1]
        old=sum(max(0,s-end) for s in starts); ep=max(0,-end)
        assert old>=ep
        count+=1; fail+=old!=ep
    print(n,count,fail)
```
构造两张 Maker 订单，假定准备时 Mark 都为72、手续费2bp，买0.07 SOL@72，卖0.07 SOL@71.90；成交时盘口允许各自 Maker，非实际成交记录。买费0.001008，卖费0.00100660，W1=-0.001008，W2=-0.00901460；原计费0.01702120，episode 终点净损失0.00901460，重复部分0.00800660（原为1.888x）。两笔订单已平且所有费用已知，反例与实际亏损额度无关。
整数穷举按 2/3/4/5/6 个共同终点周期枚举财富序列，25/125/625/3125/15625 条，原与 episode 不同的分别10/70/400/2146/11200，总19,525条，13,826条不同；全部 old>=episode，条件仅为代数假设，不是市场频率估计。共同起点 W=0、共同终点 W=-0.1，1/2/5/10/50 个计费锚分别消耗0.1/0.2/0.5/1/5，episode均0.1；50个周期不是现场发生事实。
漏费最小反例（抽象状态）：平仓时已知财富0，终态且费用未入账，旧函数可以结算0；迟到手续费0.001 后 W=-0.001，周期已删除且 charge id 固定，正确完整结算应为0.001。必须进一步以生产 Rust 事件链验证实际可达，不可把该反例当部署故障记录。
不返还例：两个已结清且隔离的 episode，+0.2 与 -0.1，累计负部损失0.1，而授权净利润0.1不能把已消耗的0.1清零。

## 候选比较与决策
A 保留每单账户差：无需开发，但数学反例否决其作为精确经济损益归属。B 单一识别 episode：从权威平仓且义务/费用/现金水位完整的切面起，覆盖相关识别订单、成交、退出与 Funding 等真实现金事实；结束于完整核账平仓且无未决命令和终态缺口，按同一精确账本差取正部。非负已结算 charge 不返还；同一 episode 内的净额处理是政策选择，不得默默放宽当前授权。C 逐 lot FIFO/独立子账本：可解释单笔贡献但额外分摊、部分成交、保护退出和 Funding 复杂，现阶段不批准。D 直接全授权净亏损或重置 consumed：违反不扩权，否决。
研究采纳 B 为候选计量语义，先批准不改变授权的结算完整性修复及真实归属诊断；B 替换生产预算之前由维护者确认损失口径。若不能明确隔离识别与经营库存（含重启初始带仓），不能把整个账户财富自动归识别；保留现有保护权限，不强制新增交易/平仓，不批准隐式增险。新进入 Identification/Operating 的增险须有合法的已结清边界或明确证明的归属；现有仓位的撤险和安全管理不能被预算结算阻塞。
保留每单风险预留及保护、账户核账、总亏损 ratchet、现有 fee reserve。未成交已确认、无潜在执行及相关真实费用时立即释放，不需等全局平仓。已成交且未完整结算的预留继续保持，不能因候选 episode PnL 恢复就提前释放。若费用/现金晚到，采用完整覆盖水位或保留相应保守未决准备；在不能证明成熟时不得最终释放。
若维护者明确授权 B，使用现有 WAL 原子提交 episode start/end、精确现金差、charge 消费与 reserve 释放，单一活动 episode、单调 ID、水位及必要的真实订单归属；已结清状态不得永久留全量 zero-charge map。O(1) 账本财富查询及累计 charge（已有 ledger 聚合），活动预留 O(A)；必要历史证据仍保留，不能以 ID 水位替代未决义务。不要重复计算每个过去周期的财富；任何聚合上界改变都须独立证明。本轮不授权用净额法减少现有风险预留。已有历史 consumed 不降低、不重新给钱、不删除未结事实，迁移须与权威 WAL/真实核账和用户授权匹配。若旧口径与新口径不一致，报告两者，不默默切换或补偿。
最小 Codex 合同：先修成熟结算门（同一 WAL 事务后完整终态、全部应有 fills/fees/cash、全部未决义务；用现有 session_settled/核账机制，无第二状态机）；验证 TRADE_LITE→晚费、重复回报、终态、保护退出、Funding、重启，保持真实事实可入账、撤险不停。增加只读共同 episode 归属核对（非第二账本），对照现行 charge、预留和累计金额；给出本记录的最小反例实测。待明确授权口径再替换旧预算消费，不得先删除风险保护。完成后更新规范合同与验收、删除无消费者旧路径。
下一轮所缺最小证据：一个完整且包含至少两张有成交识别单的东京 WAL 生命周期（或当前最小独立 Rust 事件反例），记录 command/managed ID、trade/fee/Funding identity、起止 exact wealth、账本 position、全部 pending/terminal、reconciliation cut、各 reserve/charge、consumed_experiment；另需一个 TRADE_LITE 与完整费回报先后顺序；不需要全部原始行情或凭据。没有真实共同 episode 就以 NotVerified 记录，不要为了证明故意增险。

## 文献（支持数学定义，不直接提出本项目算法）
- Carmona & Webster (2019), The self-financing equation in limit order book markets, https://collaborate.princeton.edu/en/publications/the-self-financing-equation-in-limit-order-book-markets/ ; preprint https://arxiv.org/abs/1312.2302 — 统一自融资关系与交易摩擦。
- Cartea & Jaimungal, Risk Metrics and Fine Tuning of High-Frequency Trading Strategies, https://doi.org/10.1111/mafi.12023 — 交易终端财富、库存及资本风险。
- Chekhlov, Uryasev & Zabarankin (2005), Drawdown Measure in Portfolio Optimization, https://ideas.repec.org/a/wsi/ijtafx/v08y2005i01ns0219024905002767.html — 路径回撤与终点财富为不同风险量。

已证明：共同终点重复归属代数；不返还累计负部与授权净亏损/回撤不同；结算缺显式完整性门。
已证伪：不同 command 的幂等即可保证经济损失不重复；共同账户差可以独立赋给每单；当前函数只看平仓无活单即可证明金融事实完整。
尚未解决：实际 Tokyo 重复损失/漏费数量、生产漏费路径可达性、历史归属迁移、维护者批准的独立识别亏损口径、总授权期锚点（独立研究）。不改变已批准的市场模型或库存架构。

## 2026-11-30 实现与现场取证

源码 `d97bbe3b2e2bb431cc7f76873db77abc04ab4ece`，分支 `r001-clearance`。

已成交识别预留的结算要求同一核账事件给出完整 fills、cash、orders，已确认平仓、晚费和工作义务清零，并在本次核账范围内核实算法单清零。已确定无成交且没有剩余执行可能的订单可以释放。识别开组记录精确账户交易现金，完成组记录结束精确现金和这一期间实际消费的预算。状态只返回最近一次已完成的共同切面。该对账量包含同一账户期间内的已记经济流，资金归属需由订单和现金身份另行核实。生产沿用已授权的逐命令收费口径。

东京旧版预算已消费 45,681,514 个 money atoms，有 2055 个零收费身份、59 个非零身份及零个活动周期。现有取证无法从金额重复推导重复归属或晚费数额。完整共用终点周期、新版释放时序及逐笔利润未获实机证实。

## 2026-11-30 当前集成状态

后续集成的最终设计 §7 已采用连续识别经营区间口径，当前源码在 Engine 创建及恢复后启用该口径。首次识别增险记录精确交易财富起点；完整核账确认平仓、费用、订单、现金和算法单均无缺项后，以区间起点财富减结算终点现金的正部计费，再按结算货币原子向上取整。已消耗额度单调保留，每张活动订单的准备金仍单独保留。无成交且执行可能已终结的订单可先释放其准备金。

当前 Core 132 仅保留聚合的 `consumed_experiment` 已用额度字段；逐命令收费身份、归档索引和旧识别起点恢复路径已删除。Core 127–131 WAL 和检查点不能由当前读者加载，且没有经核验的完整交接器。旧实例的逐命令累计额度、共同区间起点、账务及充分统计尚未证明可完整转入当前格式，因此必须保留旧 WAL、检查点和学习状态，直到基于权威账务与原始订单事实完成逐项交接。东京完整区间、晚到费用、Funding、保护退出和重启顺序的运行证据仍为 `NotVerified`。本节记录后续实现状态，不改写上文研究决策与旧版现场事实。

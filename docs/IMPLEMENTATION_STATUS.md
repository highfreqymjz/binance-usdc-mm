# R4 实施交接、顺序与验收（2026-12-09 UTC）

唯一数学：[FINAL_SYSTEM_DESIGN](FINAL_SYSTEM_DESIGN.md)。权威：[SYSTEM_INVARIANTS](SYSTEM_INVARIANTS.md)。本次设计更换算法，未修改 Rust 生产代码，未编译、未部署、未变更授权。源码审计基线 [b1ae6f8c / #704](https://github.com/highfreqymjz/binance-usdc-mm/commit/b1ae6f8cd4f219690e88335fc8994aaf559571fa)；此前工作进展见[旧状态固定证据](https://github.com/highfreqymjz/binance-usdc-mm/blob/ce7c0230de74f371318d5a3024d942ba78e3e299/docs/IMPLEMENTATION_STATUS.md)，不作为执行指令。旧工作树报告 55 项局部测试通过，不是本合同/最新 SHA 的验收。本次独立 Python 算术核对：示例 Bid=.00180、Ask=.00095、Both=.00375；双侧同边际同 E[K_bK_a]=1 的反例截断交叉矩分别 17/36、15/36；两状态 tilted 生成元（含真实自循环价格标记）与有限差分导数最大差约 5.3e−13。仅验证公式/示例，不是 Rust 实现测试或性能证据。当前所有任务按新合同 NotVerified；不能将旧仿射/事件树的实现标为新计算完成。

## 最新数值算法修订证据（设计研究，不是 Rust 验收）
上一轮独立确定性 Python/SciPy 实验比较稀疏后向 Euler、指数作用、TR-BDF2、中心化增量均匀化：常规混合的410状态120秒例，均匀化约14ms、八小时约25ms；慢混合例 TR-BDF2 更快，不能保证普遍优势。实验模型为合成 Markov Reward 数学链，不是市场回放/模拟成交；未取得目标机真实 L、私有数据或生产延迟。实验容差/预算/状态数不进入策略配置。另已演算两尾界、代表中心冻结、队列信念、正资格与联合搜索反例。现行合同选中心化均匀化；比较算法不纳入生产。A2/A3 必须独立复现实验及真实消费者；A4 实测最坏慢混合、覆盖与刷新，不可宣称必达性能。
本修订不改变上一版目标、授权、X/M、BBO 风险、真实终端和安全约束。没有新增 Rust 代码或生产测试；所有工作包仍按真实证据记录 NotVerified。实施依赖为 A0→A5/A6→A1→A2→A3→A6/A4→#411→#408。

## 现有可复用与实际阻塞
- 保留权威 Core、协议、订单代际、WAL、durable Attempt、Watchdog、真实资本/已用额度、X/M 与已识别路径现金风险原语；现有 terminal 责任、private FIFO/竞争时钟和公共 QR-Hawkes/在线更新是复用起点，按实际消费者核对。
- #704 已实现部分私有队列转移、竞争风险、经济尾部、T/C 方法；其事件树传播、Mark 固定覆盖门、旧参考表调用和未完成命令后继不是新实现。生产参考发布仍缺、联合评分仍有旧区间门、私有新标签未接通；不能部署普通经营。
- 现有 Special 历史与真实现金保留；前瞻分支/第二槽/日历资格应退役。风险仍为现行 BBO 暴露代理，去噪风险不在本次授权内。

## 唯一任务顺序与关闭证据
维护者决定（2026-12-09）：批准以真实订单生命周期校准条件服务分布，并且只在有观测覆盖的条件域使用。该批准不把公共聚合成交量 `q` 或 `nq` 视为自有服务量；尚需实现并验证条件分布、覆盖判定和未知域传播。
| 顺序 | Issue/负责人 | 真实交付 | 状态 |
|---|---|---|---|
| 1 A0 | #485/#406 | 冻结 stage/project/row/evaluate/score/epochs；唯一集成、workspace 编译、现有真实权威接口 | NotVerified |
| 2 A5 | #410 | X/M、统一逐事件奖励、真实资本/费用/普通 Funding、处置模式与残余责任；删除 Special 前瞻 | NotVerified |
| 2 A6 | #409 | 本合约条件暴露校准、联合标记、FIFO 概率过滤、生效/ACK 相位过滤、在线拟合，提供 A1 输入 | NotVerified（工作树未提交）。Learner 新增触价移动联合标记表：每个非成交触价帧的 (Δbid, Δask) 原子频数（`MarketStatistics.touch_shift_marks`，与待定队列同步的 `pending_shift_changes`，旧检查点未保留的计 `touch_shift_unresolved`），发布到 `ExecutionEvidence.touch_shift_marks/touch_shift_unresolved`（serde 默认兼容旧 WAL/检查点）；单测核对。新增 `control/condition.rs`：Hawkes 记忆条件链——真实记忆观测点（停留时间权重）按通道强度半开盒成叶，叶行为暴露加权：成交按 MarkLaw 有限箱逐量、几何尾按后继叶切段闭式积分（不丢尾质量），记忆跳 h+βg(q) 投影到后继叶；无事件衰减以确定出叶时间 τ 的 1/τ 转移（声明的时钟近似）；无暴露叶无行。新增 `kernel/phases.rs`：命令解析时钟 R 的有限年龄相位律，逐相位精确保持应答概率 q_k 与受限均值停留 m_k，0 龄原子即时应答，尾相位用已发布上界作均值（声明），份额未知/无尾界为 Unknown，粗化断点精确合并。核对：成交质量守恒、尾段与几何直接和一致、衰减出叶时间闭式、相位矩与合并。维护者决定（2026-12-09）：成交联合标记无对齐份额记 Unknown；触价移动与簿通道联合记录（生产 Hawkes 仅两成交通道，无重复物理事件；自有挂单在最优价时该侧不可远离）。缺口：所有未对齐服务仍为 Unknown；获批的真实生命周期条件服务分布尚未实现，必须对未覆盖条件域保留 Unknown。条件链与相位律尚无生产调用者，相位数的前瞻比较选择未实现。 |
| 3 A1 | #407 | 非笛卡尔条件流量聚合、残差细化、CSR L/b、完整条件后继、反应式转移，按需 T/C，不再使用事件树 | NotVerified（base `2a4731d9`，工作树未提交）。`kernel/generator.rs`：`EventLaw::predict`（事件率+联合标记律：按真实顺序的 `Change`、后继条件叶、命令相位、Trader 是否可观察）、`ReactivePolicy` 只读 `Observable`（生效未回执的订单未知，拟合相位不可见）；责任类 `ClassKey` 粗叶 + 11 维特征半开盒分割，积分点随特征移动，硬投影唯一；`build_rows` 按 §4.2 流量聚合 L̄_ij=W⁻¹Σω_zΣκ w_j(z'_π)、b̄_i=W⁻¹Σω_z b(z)：调用方暴露点定义暴露叶，仅被到达的叶以父叶到达流量为声明目标分布，积分点或权重变化即重建受影响行直至平稳；逐点逐标记经 `joint_fill` 转移，可观察时才执行 π；b 为跳价前库存 u q ΔX 与风险、Maker 成交对 X 及费用、请求、资本秒的评分；真实自循环计奖励不入 L；未知行 Missing、预算停止 Unbuilt，不补零/自循环。`uniformized_moments`：计数扩展上 g'=Lg, w'=Lw+L¹g，Fox–Glynn 众数递推窗口权重（Λs=1000 无下溢），Chernoff 及一阶尾界、窗口归一误差。共享定价 `joint_fill::EventPricing`。核对：21 状态相邻游走 7 叶保留 12 条有向跨叶边（中心构行会冻结）；A=0/20 混合 Poisson(5) 首 lot .4966≠均值 .0137；到达流量加权 (1·2+3·6)/4=5；单成交链 1−e^{−λs}（含经 `value::evaluate` 端到端）；tilted 有限差分导数；17/36 vs 15/36；π 仅对可观察事件补单并计请求；观察等价；分割划分。缺口：无生产调用者——生产 `EventLaw` 需 A6 条件事件/联合标记律（成交后 BBO、命令相位、FIFO 信念），暴露点需 A0 `stage`/真实 cut；未回报成交潜在相位未建模（`Serve` 拒绝）；残差 E(z,s) 细化/兄弟叶合并判据未实现；旧事件树仍在 `kernel.rs`，待 #411。另新增生产事件律 `kernel/market_events.rs::ProductionLaw`（`EventLaw::predict` 现带 `SolverWork`）：条件链成交（尾段按 MarkLaw 精确分到每个数量）× 该总量的对齐成交份额（服务量在自有价位作 `Serve`，节点 BBO 变化），按维护者决定未对齐份额（超出舍入）记 Unknown；条件衰减出叶（不可观察）；触价移动经验联合律（未解帧 Unknown；自有挂单在最优价时该侧远离标记结构性不可能、移除其速率）；在途命令按相位律应答（Reject/Cancel 在回执 Resolve，Post/Amend 生效需新代际排队→Unknown）与老化。模型状态缺的输入一律 Unknown：前方队列后的可见量、新代际加入的队列、自有成交回报时钟（`Serve` 触及自有单即 Unknown）、带资本敞口状态而无 Official Mark 坐标者。Official Mark 前瞻律 `MarkUpdateLaw`：`MarkReceiptPair` 新增收盘接收时的经济 BBO（`closing_bbo_atoms`，学习器在收盘接收时读取），更新率=对数/覆盖接收区间秒（离散更新时钟按同均值指数时钟读取，声明近似），更新时 M 由经验基差 2M−(bid+ask) 等权原子锚定当前 BBO 中点；缺 BBO 的接收对使律 Unknown，不插补；状态带 M 即传播其更新。核对：全对齐建行、含未对齐即 Missing、自有挂单阻止远离移动、Mark 率与基差后继。前方队列移除：订单在其最优价时每个前方 lot 按 `QueueRemovalLaw::ahead_rate` 离开（每事件 1 lot，基律声明的 lot 交换性近似）；ω=1 时速率与可见量 L 无关为精确，ω≠1 需 L（模型状态未带）→Unknown，订单不在最优价（基律仅测于最优档）→Unknown。修正：成交/触价移动路径原把 BBO atoms 与 tick 价格混用，现统一按 `tick_atoms` 换算；`Observable` 不再暴露真实前方量（潜变量，策略只读信念）。缺口：基差律与触价律尚未按条件叶细分；L 的演化律、新代际起始队列、自有成交回报延迟仍缺；无生产调用者。 |
| 4 A2 | #407 | 中心化增量均匀化、两种尾界、真实日历/终端、时间条带及相容 π/V 发布 | NotVerified（工作树未提交）。新增 `control/value.rs::evaluate`：仅 CSR matvec+中心化，d₀=C((LG+b)/Λ)、d_{k+1}=C(Pd_k)，Λ=laziness·max 离开率，L=0 直接 G+sb；drop/hold 两尾界各配各近似，稳定 Poisson 尾（均值下正项 CDF 与 M1=(x−m)S+xp、M2=((x−m)²+m)S+x(x−m)p，均值上直接正项和+几何余项，Lanczos lnΓ 误差界）；E_d 递推、权重/累计舍入、G 与 b 区间输入误差；多节点时间条带共享 d_k；未建行及到达它的行不可估，其余闭子系统求解；预算耗尽返回部分和+有效 drop 尾界；`read`、`action_difference_error`=‖w_a−w_0‖₁E_V/2+E_other、`interpolation_span_error`=Δs²span(L(LG+b))/8。核对：两状态成交链闭式（含 Λs=1000）、快慢混合、非对称、双闭合类不同增益（hold 生效）、周期链（laziness 1/2）、L=0、停止部分和界、Poisson 尾与直接和、插值界。另有 `calendar_jump`（§5.2：跳跃奖励一次 + 非负归一后继投影，后继不可估即不可估，误差非扩张传递）与 `Segment.terminal_available`；`improvement_residual`（§5.3：ρ=b_π'−b_π+(L_π'−L_π)V^π 及舍入界，全域 ρ≥−误差才判定改善）。核对另含两段+Funding 跳跃对稠密参考、不可估传播、改善残差对参考。缺口：真实 Funding 日历（nextFundingTime/费率/Mark）与 T/T_g 处置终端行（A5 输入）未接；π' 生成与相容原子发布未实现；无生产调用者。 |
| 5 A3 | #407 | 真实联合合法 plan→stage→查表 B=A−ε→有效区域索引/搜索→Desired/Diff；去全局区间门、固定候选、H；正机会及补单生产 fixture | NotVerified（工作树未提交）。新增原语 `control/search.rs`：`select` 按 §2 取最大正 B=A−ε（并列保留现任再按稳定合法序，无正 B 留基准，Unknown/非法只排除自身）；`search` 以 `RegionSpace`（有效上界/不可行证明/精确代表/等价判定/合法边界分割/实际评估）做最优优先剪枝，无有效上界的区域只分割不剪枝，提前停止报告未解区域数与有效上界缺口。核对：A=.0030,ε=.0040 vs A=.0020,ε=.0001 选后者；39 个非凸、含非法区域/非法峰值/不同误差/无界区域的随机网格与独立穷举一致；提前停止保留正赢家与缺口。缺口：真实 Core 合法域→plan→stage→投影→`value::read` 的 `RegionSpace` 实现与 Desired/Diff 接线（依赖 A0 stage、A2 发布）；旧 select 区间门仍在生产，待替换后 #411 删除。 |
| 6 A6/A4 | #409 | 冻结/成熟标签→新发布→下一评分；资源和实际覆盖、热路径 P99、非阻塞发布 | NotVerified |
| 7 | #411 | 删除被替代代码、配置、生产消费者及旧文档；同版恢复/历史保全 | NotVerified |
| 8 A7 | #408 | 独立第一阶段资格验收；批准后才有第二阶段真实经营 | NotVerified |

A0 协调唯一文件所有者，独立 worktree，禁止共享可写 checkout。A5 与 A6 非冲突原语可并行，A1 可用明确解析 fixture 开发但必须消费真实 A5/A6 后才能通过。A4 非冲突基础工作与独立审查可并行；不要再完成被替代的旧 A2/A3。每次交付更新本表与本轮真实 SHA/调用链/结果/阻塞，不积累平行规范。目标机实测必须绑定真实源码、构建、配置、模型、WAL/授权。

## 第一阶段：生产资格（不要求已证明盈利）
1. 通过完整 workspace check/test、release 构建；独立数学反例见最终规范 §8，包括正机会实际 Desired、Keep/撤改、真实补单、联合多 lot、风险/资金边界、无关缺失不阻塞。测试只用解析/确定性 fixture 和真实观测的前瞻预测核对，不建回测或模拟成交系统。
2. 权威协议、账务、账户、合法域、durable Attempt、围栏、Watchdog、同版恢复、旧义务/已用额度迁移及配置真实核对。不得为达到资格绕过安全。
3. 目标机实测有意义的 cut→Diff P99≤5ms（含排队）、纯计算、WAL、发送/生效、资源峰值、报价搜索覆盖和后台发布耗时。缺少现场机器证据时 NotVerified；任何只读/目标机测量仍按现有权限，不能自动启动普通发单。
4. 维护者核对实际经营资本、风险/停止与保护权限、T/T_g、旧实例和待部署 SHA，明确批准后按 OPERATIONS 新实例交接。不存在先证明 Alpha 才批准收集真实数据的循环。

## 第二阶段：授权内真实经营研究
真实在簿率、空档原因、成交/撤单/补单、队列、markout、预测 T/C、费用/Funding、净财富、条件误差及新发布消费。按真实依赖与样本不确定性评估是否继续；不设固定 500/2000 笔门、固定利润或收益保证，不据缺少正样本断言市场无 edge。所有者事先批准资本、保护及停止标准；没有授权不能上线或增加风险。阶段一可 PASS 而阶段二 NotVerified；后者不能伪造，真实证据到齐才关闭 #408/总合同。现有风险、亏损锚、杠杆及已用额度保持不变。

## 记录规则
每个工作包记录：base→SHA/PR、负责文件、实际消费者、数学/协议/编译证据、已删除项、当前覆盖与阻塞、下一步。历史仅保留 Git；最终只有数学、权威不变量、当前实施与运行/部署手册，不另写旧算法或过渡方案。

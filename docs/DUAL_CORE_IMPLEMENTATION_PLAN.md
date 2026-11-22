# 双核心最终实施合同：Trading Core + Learning Core

> 规范日期：2026-11-22。本文是**目标架构和 Agent 实施合同，不是已实现声明**。与 [最终设计](FINAL_SYSTEM_DESIGN.md)、[数学假设](MATHEMATICAL_ASSUMPTIONS.md)、[实施路线](IMPLEMENTATION_ROADMAP.md)、[源码状态](IMPLEMENTATION_STATUS.md)、[运维](OPERATIONS.md) 联合使用。历史现场证据按当时 SHA 保留，不得用最近的编译成功追认生产验收。

## 1. 第一性原理与唯一策略

唯一目标是：在指定账户、真实规则与费率、排队、执行延迟、Funding、库存退出和固定绝对授权终点 T/处置 g 下，选择相对可执行基准具有保守可清算净财富优势的动作。高成交率、市场预测似然、局部数学证明不等于盈利证据。保留 QR-Marked Hawkes、Joint Bayesian、动作条件 Fill–Markout–Queue–Exit 和同一财富 QVI；不引入 RL、另一套策略、库存投票器或固定 spread/TTL/手数。

五条不可破坏的规则：
1. **单一交易真相**：Trading Core 是真实市场输入的唯一交易消费端、权威账户/订单状态的唯一写者、Core WAL 和已激活后验的所有者，只有它能经独立资金授权发送指令。
2. **双计算进程、共用数学库**：Trading Core 和独立常驻 Learning Core 是不同 OS 进程，但共享模型/schema/核语义；两个程序不是两套 Core。独立 watchdog 只负责保护/核账。
3. **Learning 只读**：Learner 只读已提交因果事实和成熟自有订单结果，只提交内容寻址 CandidateRelease，不能写交易 WAL、替代账本、直接发单或修改风险预算。
4. **固定经济合同**：模型更新不得重置绝对 T/g、仓位、账户、在途订单、亏损与请求资源；Shadow 永远无发送，Real 另外需要资金、账户、交易所和风险资格。
5. **有计算边界**：不承诺任意高维连续-离散-隐藏过程的实时精确全域最优；必须披露模型支持域、escaped mass、数值/统计/模型误差和无法识别的反事实。预算不足时不新增风险。

## 2. 权限、故障和进程职责

|合同|Trading Core|Learning Core|
|---|---|---|
|实时输入|真实 WS/REST 公私有流、账户、权限、时钟|已提交 WAL 的只读游标、成熟订单结果|
|内部状态|订单簿、Hawkes 记忆、联合后验、真实执行 FSM、账务、库存、资本与风险|增量统计、拟合进度、预言/失配评分、候选生成及报告|
|计算|增量过滤、合法动作枚举、局部/有界价值与控制|参数识别、模型结构比较、可复用转移算子与 continuation 编译|
|输出|经过授权和风险核验的真实命令，WAL 和模型激活结果|不可变候选 ModelRelease + 来源水位/支持域/误差|
|故障|模型失效可停止新增风险；账务、撤单/核账/已授权减险继续|可停机、崩溃、OOM、重启；不得杀死/阻塞 Trader|

保留当前两个 Rust crate 的数学/协议定义。优先由现有交易二进制演进出一个独立常驻 Learner 二进制，不要求增加第三个业务 crate。现行代码已有 `learner-evidence` 独立常驻进程入口、持久 WAL 消费游标和候选评分/重过滤；`model-build` 仍是短命计算进程，Trader 仍保留部分协调线程。**这只是代码交付，不等于已有 Linux 独立 systemd/ACL/cgroup/OOM 与完整 Active→QVI 的验收**。

## 3. 唯一因果证据链和存储

Raw 来源证据（Evidence WAL）、Core 真实状态/决策 WAL 和 LearningStore 成熟标签保留各自现有权威职责，不能增加第二份交易账本、独立策略 WAL、独立交易用订单簿。事件来源身份、epoch、native sequence、receive/apply/exchange clocks、evidence hash、Core sequence 与 chain hash 可关联。晚到消息不得按交易所时间偷渡到更早的策略可知集。

Learner 提交水位游标至少标识：实例/账户、Schema、Core WAL sequence、chain hash、source epoch、学习模型/统计版本及成熟标签 cut。持久化游标只在相应统计和结果真正持久化之后前移；重启按序重放，幂等去重。已提交但 Collector 未处理完是 WorkerLag：由 WAL 续读；交易所或留存链缺失是真实 SourceGap/UnrecoverableLag：停止该统计区间，**不能把断流作为 Hawkes 的无事件生存证据**。归档删除须同时满足 Core 恢复、Learner 游标、未成熟标签和独立审计的保留要求。

预热与统计只存紧凑特征/事件、不可变共享段、来源覆盖版本引用、少量状态矩和必要紧凑历史。对固定 Hawkes 核基可维护记忆、累计计数、sum log λ、补偿积分；对需要改变衰减基或非线性参数的拟合仍需要必要事件序列，不能冒称固定维充分统计。模型发布、其后验和关键风险资源需要可恢复；每次 Bellman 的临时图与数值工作缓存不需要逐包写成交易事实。

## 4. 实时模型的算法

**Market**：有效 L2 深度、Trades、Mark、真实费率/账户与来源质量共同驱动可用的盘口、OFI、imbalance、价格、价位间距、剩余深度与 freshness。QR-Marked Hawkes 提供各类事件的条件强度与 Mark 分布；固定指数核记忆用 H_k(t+Δ)=exp(-β_k Δ)H_k(t)+event_k 增量递推，禁止每条消息重算整个历史。

**Hidden market and execution**：维护 b_t=P_M(Z_t,Θ|F_t)，包含有限市场 regime、参数假设、队列 ahead、未确认命令、潜在 Fill 与通知时钟。完整可见的静默用累计 hazard survival；不完整或断流期间禁止当成 no-fill。Regime 的有限状态转移可评估 CTMC/Uniformization；队列/通知有限态用条件 CTMC、PGF、稀疏 CME/FSP；可分解的线性 Gaussian/OU 用解析传播。Rao–Blackwellized 条件混合是可评估优化，**不是所有价格相关 Hawkes+风险路径的通用精确分解**。

**Joint physical event**：同一次主动 Sweep 必须同时更新盘口、Hawkes、可能发生但未通知的自有 Fill、现金、库存、财富、风险及其后送达的消息，不允许把 Fill 与价格边缘概率机械相乘。同一事实入账一次。一般连续-离散耦合若未能取得有效路径界，就返回 Unknown、escaped mass、必要财富与风险包络，不声称严格证书。具体有限支持见 [COUPLED_CLOCK_ACCEPTANCE](COUPLED_CLOCK_ACCEPTANCE.md) 与 [数学假设](MATHEMATICAL_ASSUMPTIONS.md)。

## 5. 净财富 Semi-Markov / QVI 控制，避免重复求解

统一目标 V(t,b,R)=sup_π E[W(T,g)−运行成本|已知 b,R]。T/g 固定而非随每次复核无限滚动。Trading Core 在真实事件或已计划复核时生成合法整数 tick/lot 的 Wait、Post、Keep、Cancel、Amend/Replace、被动退出与经授权 Reduce，包含在途订单/隐藏 Fill/请求成本/实际 signed Maker/Taker 费率及 Funding。

对每个动作 a，预测直到下一次**可见**重要事件或复核 τ 的联合财富增量，加同核、同模型身份、同 T/g 的未来 continuation：Q(a)=E[ΔW(t,τ)+V(τ,b_τ,R_τ)|b_t,a]。未来信息只能在实际可见时被使用，禁止每条隐藏物理分支分别选择最优动作。比较 ΔQ(a,a0)，a0 是可执行基准，不是虚构不下单后的反事实 Fill。库存继续持有、被动卖出、主动减险的价值由同一 QVI 决定；策略 TTL/复核间隔由动作价值决定，账户/数据硬安全超时仍显式保留。

**计算分工**：Learner 对已批准模型离线/后台编译共享转移模板、状态支持域、可复用未来价值和风险/处置包络；Trader 热路径只做当前 b 的增量更新、首达/稀疏传播、价值查询和必要局部精化。现有 Rooted Sparse QVI 已有共享图/有限 continuation，但已实现部分 flat/固定处置的发布区间核验及同工件有界后缀缓存；一般持仓/在途状态的全部未来控制问题、完整风险证书与目标 Linux 性能仍需验收。

所有已评动作保留可信价值区间；只有证明上界才能剪枝。未评合法动作上界未知时只能声明已评范围，不能声称全动作最优。候选相对基准的保守下界不能覆盖数值、统计、结构、延迟、选择和退出误差时禁止新增风险。计算截止、过期模型/缓存、路径风险未知时采取安全合法基准或明确拒绝；不复用失效 Proposal。

## 6. Learning 的五种自适应

1. **实时动态状态**：Trader 在每条事件更新 Hawkes 记忆、市场状态/隐藏队列/执行后验及 Θ 权重，不需要重新拟合或发布。
2. **市场参数**：Learner 使用真实有覆盖的事件流估计 Hawkes 基线/激励/Mark、有限状态转移 q_ij、可支持的价格律；可采用约束 MLE/有限状态 forward likelihood、必要正则化与时间外评分。参数不可识别或越界时拒绝。不能把固定核的在线似然统计直接当作新 β 的充分统计。
3. **自身执行参数**：事前预测、发单尝试、ACK、部分成交、CancelPending、右删失、到达区间、延迟、成熟 Markout 与退出结果按订单世代和 WAL cut 关联；通过条件 hazard/生存分析和联合 Fill-价格模型更新，绝不伪造未尝试动作的反事实结果。
4. **模型失配与切换**：在线对数预测评分/校准漂移触发有界挑战，候选只用训练期拟合，在未见过的后续事件上与在位模型比较；额外检查当前动作价值与风险域。预测评分更高不自动表示真实盈利或获得 Real 资格。
5. **学习反馈**：每次真实亏损按实际路径、费用、Funding、完整库存退出归因，而不是“亏了下次不买”的硬编码反转；正式经济改善须由时间外成熟订单和可清算账户净财富验证。

`OnlineFilter` 的固定 Hawkes 律统计/恢复、常驻 `learner-evidence`、WAL 驱动预热、候选构建/评分与重过滤已有代码；完整拟合仍读取保留的 Dataset。2024-01-15 公共成交的 Hawkes 留出 NLL 和单进程序列化恢复实验是**局部历史证据**，不证明联合 Bayesian、自身订单学习改善盈利或目标 Linux 无发送闭环。[证据边界](CONFIG_AND_EVIDENCE_TRUTH.md)。

## 7. CandidateRelease 与原子发布

跨进程只交换三种语义：CommittedEvidence（事件/水位与成熟结果）、CandidateRelease（编译模型、观察与执行律、核/价值/风险版本、绝对 T/g、来源 cut、支持/误差、不可变文件 hash）、ActivationResult（激活水位/接受或拒绝/原因）。

Learner 在 WAL cut k 上拟合，冻结候选后历史重过滤到 k'，为符合范围的执行状态生成可继续后验，并将重型校验/内存分配/编译/序列化全部放到 Trader 热路径之外。Trader 核对当前资金和权限、source freshness、模型与旧订单坐标兼容、必要的执行风险、模型身份及同 T/g continuation，再按序追平 k' 之后少量连续证据；超过预算或不兼容即拒绝。只有唯一单写者能在 WAL 中原子记录 ModelEpoch + SeedPosterior + version 切换并使旧提案失效。模型升级不得重置旧风险、库存、未知订单或亏损预算。

兼容既有 WAL/checkpoint 版本是迁移前置条件，不能改写历史签链来让新格式看似正确。Learner 崩溃不能阻止 Trader 的已授权核账和撤险，旧模型失效时可禁新增风险。

## 8. 实际费用、Funding 与真实执行

Maker Fee==0 的旧硬限制已移除。当前状态与 QVI 新风险入口已要求可用的有符号 Maker/Taker 费率表；真实经济仍须核对账户费率来源、精确币种/舍入、实际 Funding/处置和账户周期。费率未知/过期继续阻断新增风险。不能只删除 gate 而不补来源、账本与资格。Funding 跨期限、真实处置和尾部库存风险在同一财富过程，未建模的下次结算必须显式限域或补充现金事件。Post-only、WAL durable-before-send、UNKNOWN、部分成交、撤单竞态、Fencing、独立 watchdog、可验证退出不能削弱。

## 9. 资源与技术取舍

Trainer/Learner 需有单独 Linux 进程/用户权限、cgroup v2 memory.max/cpu.max、可取消任务/进度与只读证据，真实 OOM 不得连带杀 Trader；nice/CPU affinity 仅优先级提示，不能替代内存隔离。优先消除每包哈希/JSON/审计扫描、复制序列、重复编译核、每次重哈希模型/重建 observation map 和完整 Bellman 重求；再评估连续内存布局、SIMD、稀疏数值库。可考虑 zstd（冷归档）、faer（适用的稀疏线性代数）、argmin（约束拟合），但更换库不会自动提供联合概率或财富误差证书。不默认引入 GPU、DPDK、RL、分布式总线、第二经济 WAL、合成市场利润系统和 GitHub CI。

## 10. Agent 分工、依赖和验收

|阶段|Owner|必须交付|允许关闭的唯一依据|
|---|---|---|---|
|D0 数学/版本合同|Core/集成|冻结 JointKernel、JointPosterior、QVI、CandidateRelease、WAL/权限/T/g|一套交易语义；跨代码与模型身份相容|
|D1 双进程基础|Runtime/Storage|常驻无权限 Learner、WAL 水位续接、独立崩溃/内存隔离|停止/OOM Learner 不影响 Trader 的真实账务/保护|
|D2 统计与预热|Learning|紧凑事件段、增量统计、成熟标签、冷启动/重启|真实序列覆盖与来源缺口正确；不复制完整交易账本|
|D3 联合核计算|Joint Model|Hawkes/Queue/Hidden Fill/Price/Mark/风险联合及有限支持域|同一 Sweep 一次计价，域外/遗漏明确报告|
|D4 Continuation/QVI|Solver|可复用价值、根动作首达与局部区间精化|真实根状态产出有解释的动作/拒绝，预算无失效发送|
|D5 激活与恢复|Runtime/Core|预校验候选、重过滤、WAL 原子发布、checkpoint|ObservedPrior、ContinuousAssessment、后验及同核重放一致|
|D6 费用与执行|Economics/Execution|真实 signed Maker 费率、Funding/处置、FSM/硬风险|账户证据与费用及库存财富核对；Shadow Send=0|
|D7 真实 Shadow|Integration|目标 Linux 长时间无发送运行、P99.9/RSS/backlog/拒绝及故障证据|持续 Active+真实 QVI 与恢复；不能只算安装成功|
|D8 Own Order 实验|Economics/Evidence|经明确批准的有限风险真实订单、成熟标记与净财富比较|账户/合约/发布冻结的实际数据支持或否定 Alpha|

D1/D2 与 D3/D4 只有在 D0 冻结接口后可并行；D5 集成要保留旧 WAL 恢复；D8 绝不从 Shadow 或模拟撮合生成假 Fill。旧的进程内模型生命周期只有在常驻 Learner 实际消费且能恢复后才删除。必要定向数值/账务/WAL 验证保留，拒绝无消费者的通用证明和大型模拟利润工程。

## 11. 2026-11-22 已实现与未验证

截至 `19470f68`，上述基础之外已出现独立常驻 Learner、耐久水位/候选评分、发布式固定处置区间和跨事件 bounded-inventory 后缀缓存的源码。**仍无目标机双进程故障隔离和完整后验→QVI 运行证据**。正式 lifecycle 默认样例的 PLACEHOLDER 资金/库存、缺失的 Reduce IOC 和 Core/模型 T 对齐须先解决；代码存在不等于可以用默认样例启动完整经济模型。[配置及证据审计](CONFIG_AND_EVIDENCE_TRUTH.md)。

最近有来源的真实东京 BTCUSDC 无发送 Shadow 记录仍是 [2026-11-22](evidence/2026-11-22-tokyo-lifecycle-shadow.md)：诊断模型曾安装，但 8 秒内退役、没有 ObservedPrior 或 QVI。后续提交的目标机 RAM、延迟、升级、自身订单经济资格、完整重放均为 NotVerified，直到出现冻结版本的新实际运行记录。Maker Real 新增风险资格保持关闭。

**完成定义**：单一交易权威的双计算核心、可续接统计与模型、实时同核联合后验/QVI、可证明的故障隔离和真实账户经济核账。它不等同于已经赚钱，更不保证未来利润。

# Binance USDC 做市系统交付路线

## 2026-11-22 最新交付主线：独立双核心（D0–D8）

**本节和 [双核心最终实施合同](DUAL_CORE_IMPLEMENTATION_PLAN.md) 是最新开发规范**。下方旧 M1–M6 是 2026-11-21 单服务生命周期的过渡里程碑，不表示两个独立常驻核心已经完成。

|阶段|模块 Owner|必要交付|关闭条件|
|---|---|---|---|
|D0 共同合同|Core/集成|同一 JointKernel/Posterior、QVI、模型身份、WAL/权限/绝对 T/g|Trader/Learner 无第二经济模型或订单写者|
|D1 进程隔离|Runtime/Storage|Trader 与常驻 Learner 各为一个可独立重启的进程；只读 WAL 游标、cgroup 与错误隔离|Learner 停机/OOM 不影响 Trader 账务、行情与保护|
|D2 证据预热|Learning|紧凑不可变段、固定核在线统计、未来参数拟合需要的事件、成熟自身订单结果|WAL cut 可靠可续读；来源 Gap 与 WorkerLag 严格区分|
|D3 联合状态|Joint Model|Hawkes/Regime/Queue/隐藏执行/价格/财富共享核，有效域、逃逸与误差界|同一次 Sweep 仅一次财富/风险变更，域外明确 Unknown|
|D4 实时计算|Solver|后台可复用 continuation、根动作条件传播、配对 QVI 与预算驱动精化|真实后验下持续产生可执行动作比较或明确拒绝，不伪造全域最优|
|D5 版本升级|Runtime/Core|候选预校验、历史重过滤、账户/订单兼容、WAL 原子发布及确定性重放|有真实 ModelReady/ObservedPrior/ContinuousAssessment，错误时不破坏在途订单|
|D6 经济执行|Economics/Execution|校验已实现的 signed Maker/Taker 费率与真实账户，补 Funding/退出/库存净财富、核账和硬风控|冻结真实账户/权限下可核账，Shadow 零发送|
|D7 Linux Shadow|Integration|完整真实行情、Active、QVI、资源隔离、P99.9/RSS/backlog、完整 WAL replay|目标机器同一 SHA 的证据，不是仅编译/安装|
|D8 Own Order|Evidence/Economics|另行授权、限定资本/损失的真实订单采样及成熟 Fill–Markout–Exit|完整库存周期净财富、时间外预测及风险结果有来源|

**当前与目标分离（main 19470f68）**：已经接通独立 `learner-evidence` 入口、WAL 消费/检查点/候选评分与重过滤、部分已发布 fixed-disposal 界和跨事件 QVI 后缀缓存；尚未取得目标机的 Learner OOM 隔离、真实 Warmup→ObservedPrior→QVI、长期延迟及经济验收。当前示例的 PLACEHOLDER 资金和 `joint.reduce=null` 无法用作完整可退出模型。2024-01-15 BTCUSDC 公共 Hawkes NLL/保存恢复是历史局部回归，不是 2026 目标 Linux 验收。详见[配置与证据真值账](CONFIG_AND_EVIDENCE_TRUTH.md)。D7/D8 仍分别验收。


本文是当前交付顺序和验收入口。系统目标见[最终设计](FINAL_SYSTEM_DESIGN.md)，源码状态见[实施状态](IMPLEMENTATION_STATUS.md)，数学定义与适用域见[数学假设](MATHEMATICAL_ASSUMPTIONS.md)，代码迁移边界见[清理与迁移](CLEANUP_AND_MIGRATION.md)，运行要求见[运行手册](OPERATIONS.md)。

## 交付顺序

### 1. 固定真实模型和版本身份

冻结同一发布中的代码、Market/Execution Kernel、参数后验、观测模型、QVI continuation、费用、账户规则、风险授权、绝对终点 `T` 和处置合同 `g`。明确真实数据来源、事件水位、合约和适用域。源码结构或局部数值证明不能代替指定发布上的端到端证据。

#### 核对联合状态与生成元

实际联合状态为 `S=(X,Z,Θ,W,R)`。`X` 包含价格、Hawkes 记忆和订单年龄等连续变量，`Z` 包含队列、隐藏 Fill、命令和通知等离散变量，`Θ` 为参数假设，`W` 为净财富状态，`R` 为库存、保证金、持仓时间及风险资源。

统一生成元写为 `Lᵃ = L_drift + L_diffusion + L_jumpᵃ`。一次外部 Sweep 必须在同一因果事件中更新市场、潜在自有 Fill、现金、库存、财富、Hawkes 激励和风险资源。重点合同文件为 `joint/belief_qvi.rs`、`joint/hawkes.rs`、`joint/compile.rs`、`joint/wealth.rs`、`joint/control.rs`。验收要求是同一真实事件不会被独立模块重复计数，未来风险与 QVI 使用同一版本的生成元。详见[联合核核对](JOINT_KERNEL_VERIFICATION.md)。

#### 建立域内有证的联合连续—跳跃传播

目标是计算 `P(S_{t+Δt}|S_t,a)`，而不是分别计算价格边缘和离散事件概率。保留 CME/FSP 稀疏生成元与 Uniformization、解析 Gaussian/OU/指数记忆、Hawkes 指数记忆、PGF 和区间运算。对非解析耦合建立强度及转移包络，用有证的扩散传播与离散 FSP 结合，并分别计量空间、时间、边界和算术误差。

超出支持域的概率进入 escaped mass，不得丢弃或归一化为零。按结果误差细化必要单元。预算耗尽时返回区间、未覆盖范围和 Unknown，不得宣称精确。有限体积或 Strang splitting 本身不构成误差证书。先声明可支持模型域，特别标出价格相关 Hawkes 强度等耦合。不得声称支持一般高维非线性生产动力学。涉及 `belief_qvi/evolution.rs`、`gaussian.rs`、`cme_fsp.rs`、`enclosure.rs`。详见[耦合时钟验收](COUPLED_CLOCK_ACCEPTANCE.md)与[数学假设](MATHEMATICAL_ASSUMPTIONS.md)。

### 2. 形成真实自身订单的联合执行证据

把事前候选与基准、真实发送、订单代际、部分成交、撤单与在途竞态、通知延迟、成熟价格和删失结果连到同一证据链。估计动作条件的 Fill 时间和数量、价格变化及不利尾部，并按预先冻结的时间外分组评分。公共行情和 Shadow 观测只能提供公共市场事实，不能充作 Own Fill。

### 3. 接通库存周期净财富续值

在同一物理路径上评价现金、持仓、实际手续费与 Funding、被动退出失败、获准主动减险、失联与终点处置。Markout 是诊断与预测标签，账务中只能计入一次。

### 4. 事件驱动 QVI 与 Maker 资格

对每个合法候选，与可执行基准比较 `ΔQ_W`，传递数值界和统计/模型不确定性，列出已评候选、剪枝依据、搜索范围和预算遗漏。

Maker 资格必须来自同一个联合 QVI 的动作比较、匹配的 `T/g` continuation 和独立硬风险准入。生产窗口已使用配对 Bellman 评价。签发资格仍需真实配对校准和同策略的独立路径风险验证。撤险、核账和保护路径不能依赖经济 QVI 是否完成。

### 5. 验证 Shadow、恢复与受限 Real

用相同 Core 运行真实输入的 hard no-send Shadow，复现决定路径、拒绝原因、延迟和资源预算。验证 WAL durable-before-send、UNKNOWN、CancelPending、部分成交、重复和缺失通知、断流、恢复和 watchdog。Real 还需独立账户与交易授权，并绑定合约、资本、期限、停止条件和终端处置。

### 6. 成熟学习与经济证据

在时间外数据上比较冻结版本和候选版本，记录行动覆盖、未成交与主动删失、成交延迟、费用、Funding、完整库存周期和账户净财富。发布必须关联代码、模型、数据水位和 continuation 版本，且可回滚。只有指定账户、合约、版本和授权范围内的完整结果，才能支持对应范围的经济结论。

## 自适应生命周期的里程碑

以下 M1–M6 是 **2026-11-21 单服务生命周期的过渡里程碑**，可用于核查现有代码路径，但不代表 D0–D8 的双核心目标已实现。「代码」为当时合并/局部编译声明；「运行验收」需要目标主机真实数据，未取得一律 NotVerified。

|里程碑|结果|完成判据|代码|运行验收|
|---|---|---|---|---|
|M1 自动 Warmup|无人工模型文件，从真实行情建立初始模型。|产生带来源水位的联合模型和初始后验。|已合并（#224）|NotVerified|
|M2 自主 QVI Shadow|预热完成后自动进入决策 Shadow。|有真实后验，以及 QVI 候选或具体拒绝；Send=0。|已合并（#224）|NotVerified|
|M3 持续在线适应|新事件更新假设权重与预测，含状态转移。|后验、模型版本和 QVI 始终一致，可因果重放。|已合并（#225）|NotVerified|
|M4 自动模型升级|失配触发候选，前瞻评分后原子激活。|不丢 WAL、不重置先验、不混用旧续值；失败保留旧模型或停止新增风险。|已合并（#226）|NotVerified|
|M5 执行反馈闭环|自身订单与成熟结果进入同一参数后验和每次构建。|执行预测有实际样本覆盖与时间外评分。|代码路径已合并（#227）|需要真实自身订单，NotVerified|
|M6 受限真实经营|独立资金授权下验证实际净财富与风险。|账户净财富、执行及退出结果可核账。|未开启|需要另行授权|

M1–M4 不需要自己下单。M5 的数据和 M6 需要合法的真实账户与相应授权，不由在线模型的结论自动取得。首次自身执行数据采集如要进行，是承担真实风险的模型识别实验：须另行设计明确授权、限资金、限亏损、限订单和时段的委托，使用已有 Core 的订单和保护链，并留存选择机制与尝试概率。

第二轮检查（#223）中挡路的四项已随上述工作修复：缺口锁存（#224）、Hawkes 资格所用时钟、成交概率与报价距离无关、发布误差项全为 Unknown 且不被读取（#228）。

## 交接到下游的记录

|逻辑接口|由谁交付、由谁消费|需要随结果交接的内容|
|---|---|---|
|`JointOutcome`|Core 联合核 → 续值及 QVI|动作与在途订单、同路径的成交量和时间、撤改竞态、价格、库存与退出财富，附核版本、概率遗漏和统计支持域。|
|`QuoteDecision`|QVI → Core 风险及发送前复核|可执行基准、候选价值与财富差、已评数量域和剪枝依据、未评范围 `scope_gap`、时钟水位、授权身份、复核时刻与拒绝原因。小域用穷举检查剪枝，大域记录计算预算与剩余范围。|
|`LearningEvidence`|Core 与连接器 → 非热拟合及发布|事前预测与版本、实际命令身份、部分成交或删失、费用、Funding、成熟价格和退出结果，以及来源水位与时间外分组。|

这些接口描述交付内容。Core、连接器和学习证据可按冻结字段并行开发，集成者用同一订单代际对齐记录。真实公共 Shadow 可在模型开发期间持续采集。完整决策时延从同一 Core 的真实输入测量。

## 关闭条件

每个交付项提供冻结身份、功能消费者、输入来源和时钟、失败反例、实际验证、未测项以及 WAL/恢复兼容影响。`cargo check`、局部定理、Shadow 存活时间或纸面 Markout 均不等于生产经济资格。未验证项标记为 `NotVerified` 或 `Unknown`。

### P2 与 P3 共用的路径接口

`JointOutcome` 以固定决策水位、订单代际、动作、价格坐标、预测期限及 `JointKernel::version` 标识一次预测。传播端保留同一物理分支上的路径质量、实际成交量及成交价、撤单生效、期限价格、库存和累计财富。可以对具有相同预测统计量与未来转移的状态合并质量。遗漏质量与无法识别的分量须显式返回。

财富端继续使用同一 `JointBranch` / `JointPosterior`、固定绝对 `T` 和发布的 `g`。阶段财富通过已有 `accrued_wealth` 及其界传递，后续只加该状态起算的增量续值。风险消费同一分支的 `path_risk`。Fill 条件 Markout 仅用于条件预测及评价。

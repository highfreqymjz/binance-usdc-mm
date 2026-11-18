# 完整系统交付路线：Certified QVI / Joint Hawkes / True Shadow → Authorized Real

> **权威实施合同 · 源码审查基线** `4c17feb700bee5e7f8ee118b7adc583940c34e3a`（2026-11-18 UTC）。开工必须先 fetch 最新 `main`；此 SHA 是本轮审计基线，不是对未来合并的保证。目标的经济/数学/权限定义仍以 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md) 为准；本文件给出从当前代码到 §16 的可执行顺序。与其他实施/历史快照冲突时，当前步骤及最新真实源码优先，由 #107 最终裁定，不通过文字修改经济授权。
>
> **当前结论：NOT READY FOR ORDINARY REAL MAKER.** 已合并 PR #180（共享 Full/Restricted 图）、#184（anytime 叶子）、#182（资本归一化的候选手数）、#187/#188（请求状态及真实单类命令准入）、#189（空仓安全零值和立即处置候选下界），以及 `4c17feb` 的 request-axis schema 修复；**没有**已证连续首达算子误差、Residual 上下界、真实完整 action scope、所有未来风险和统计经济资格，亦未测最新完整 Shadow 的 P99.9。

## 0. 不改变的边界

- 生产仅 `mm-core` + `exchange-connectors`、Shadow/Real 两种模式，单写者持久账务/精确整数 atoms、发送前 durable intent、fencing/UNKNOWN/Watchdog、现有真实 RequestBudget 与账户准入；不新增 CI、Paper/Replay 交易平台、合成盈利、第三个 crate、DPDK/GPU/microservices。
- **保留 QR-Marked Hawkes + 参数索引记忆 H^(θ) + Joint Bayesian b(Z,Θ) + 单一动作条件物理/观察/财富核 K + 唯一净财富 Bellman/QVI + 固定绝对 T 及真实处置 g。** 不替换为 RL/固定价差/固定 TTL/二次库存策略。离线拟合和发布与在线增量过滤分离。
- 价格、手数、层数、持有/撤改、请求与风控资源由同一 QVI 比较；`q_min·2^k` 是优先候选，并非完整整数手数的穷举或最优证明；`template_scope_upper` 不是全合法动作的 `scope_gap`。
- 用户授权、合法地区/账户和真实手续费（普通新增风险 Maker=0 条件）是外部硬边界；资金/服务器位置不得用来绕过交易所准入。无法证明正价值或不满足风险/统计资格 => 禁止新增风险；已存在风险仍须独立保护、查询、撤单、合法 reduceOnly。
- **300 Hz 是轻量候选/证书求值吞吐研究目标，不是每秒 300 条交易所订单；** 实际发送服从所有当前交易所/账户请求窗口、保护预留、排队损失与正边际经济价值。P99.9 Receive→Proposal ≤5ms / Authorized Send ≤10ms 均是待测目标，不是已通过事实。

## 1. 现有实现——不要重做

| 已有能力（核对源码时保留） | 当前局限与下一步 |
|---|---|
| `qvi::solve_sparse` / #180 共用 Full、Restricted 图；#184 有认证 BudgetLeaf | 叶子仅有价值包络；缺未来路径风险资格，包络太宽 |
| `ContinuationBound`、#175 根包络、#172/#188 模板作用域 | 不能据此认证全合法动作、连续 Operator 或普通 Maker 正优势 |
| #189 `no_new_risk_value_is_zero` + `r+J_g(S')−ε_g` | 只对声明假设成立；不是共同随机驱动的 Keep/Cancel 耦合，也未取得一般策略值残差 |
| `joint/wealth.rs` 单一自融资奖励编译器 | 可尝试解析消去**可预测、平方可积**库存下零期望连续 Mark 鞅项；不消除成交、条件跳跃、资金费、保证金首次越界 |
| `hawkes::Memory::integrated_rate_enabled` 解析固定特征的指数强度 | Queue-Reactive baseline、隐藏状态、扩散以及真实观察路径仍必须用一致的 killed operator 处理 |
| #182 `QuoteSizing::resolve_sizing` 从资本生成合法候选 `q_min·2^k` | 缺全整数区间价量联合搜索和不同资本下统计/风险支持 |
| #187/#188/#189 + `4c17feb` request-axis/schema/per-kind 根准入 | 未来无 refill 不能充当真实安全策略的上界；每类命令时钟/请求成本须一致；保持真实多窗口 RequestBudget 权威 |
| `risk_actions_qualified()` 目前拒绝所有含普通新增风险的 Release | 必须由实质 common-domain future-economics verifier 替换，**不得硬编码 true** |
| 东京 BTCUSDC 真实 Shadow 和 #191 定位后验分支超过 maximum_branches=64 | 10s/60s 图曾 >20万状态；#191 只增加定位信息，没有最新整条链路 P99.9 / Peak RSS，也不能丢失正质量 pending 事件 |

## 2. 四个硬 P0：先解决数学和安全一致性，再追求速度

### P0-A（#110 + #58）：anytime 叶子与未来路径风险

当前 `window.rs::path_admissible()` 仅遍历已展开 `choice`；`budget_leaf` 是价值界，不是路径风险证书。终端、正常完全展开、BudgetLeaf、窗口 W<T 的尾部边界必须有明确的节点分类/证书。

**修改合同：** 非真正终止的 BudgetLeaf 或任何未展开的未来分支在没有覆盖至固定 T 和 T 后 g 的同核路径风险证书时，返回 `PathRiskUnknown`；不能因没有 successors/choice 就认为后续 Clear。停止计算时保持保守保护，不放行新增风险。风险证书必须验证首达、强平/ADL/失联、未通知成交和授权的概率/损失预算。**任何概率路径风险预算都必须来自明确 RiskMandate**，不能借开发任务静默将最坏情况硬约束改为概率阈值。

**反例/DoD：** 构造保持当前分支 Clear、预算在未来首次越界前截断的真实 K 子域，资格必须 Unknown；真实完全终止且已认证风险清楚的叶子可 Clear。另检查 W<T 的截断继续风险。不得把增密网格或“数值求解成功”作为连续穿越的证明。

### P0-B（#56 + #110 + #58）：#189 立即 g 的合法性与证书身份

`Q(S,a)≥r+J_g(S')−ε_g` **只在** a 的确定/完整随机后继正确、立即调用 g 在 t<T 合法且账户授权、请求/命令 DAG、退出时间和风险资源均允许时成立。即刻 g 不能默认享受只在 T 后才授权的 reduceOnly / 特殊处置权限。

**修改合同：** 下界绑定 `(K_hash, model, posterior support, action, first-step outcome law, specific continuation π, T, g, mandate, request/risk state, terminal residual, proof interval)`；认证相同策略 π 的全路径风险，不拿不同的 QVI 最优续行策略的风险检查给立即 g 下界背书。若即时 g 未授权则该 lower=None。#189 的 `V_safe=0` 仅限完整空仓且所有非风险可达模式报酬恒零的闭包；非空仓不扩展该命题。

**反例/DoD：** t<T 时早期清算权限缺失、多个随机后继、请求安全预留不足、隐藏成交/通知未清零，各自不得获得伪 lower。独立审查 §16 的证明与源码条件。

### P0-C（#54 + #108 + #110）：请求账本与时间域一致

线上 `window.rs::decision` 用 `TimeRange{lower_ms: state.clock_ns/1e6, upper_ms: same}` 作根评估，而真实 driver 使用墙钟/服务器不确定区间及最大准入/超时。即使 `clock_ns` 对齐 Unix 经济时钟，零宽并不证明服务器窗口不确定性为零。

**修改合同：** 从已校验的 authority/driver 时间来源提供**有来源、有效期和保守不确定性**的 server-accounting time range；根部候选和 `RequestBudget::admits_sequence` 使用不会窄于实际发送门的口径，发送前仍重新预留、复核最新事实。未来请求资源可用性按命令类型成本向量和窗口状态认证；无补充额度模型通常只是可行策略集的**内逼近**，不能直接作为真实 `V_safe` 上界（它可能低估未来合法安全动作）。保持 Safety 请求独立保护通道，不能因模拟资源单位为零而拒绝必要撤险。

**DoD：** 时间接近窗口边界、place/amend/cancel/reduce 费用不同、429/418 冷却、请求时延、窗口 rollover 和保护预留的真实账本前缀都得到保守一致结论；不声称这一检查已在远端跑过。

### P0-D（#110 + #96）：消除重复 g 求解，不偷换数值语义

#189 `window.rs` 遍历干预候选时调用 `policy.disposal_value`，该函数会调用 `qvi::solve_sparse`。真实候选数多时可能重复展开处置图，并放大此前 >20 万状态问题。

**修改合同：** 与 #180 同一个 K、同一个已证明有效的状态身份和所有资源/时间/后验/执行版本，使用共享处置值子问题 memo；优先复用已验证的子图和 terminal 结果，必要时按需求解并给出计算截止。**禁止**将不同时间/请求/订单/θ 后验映射成同一状态键；缓存失效后必须重新认证。最重要的是先记录一条决策实际进入 `disposal_value` 的次数、重复键数、耗时和 RSS，再决定池化数据结构。

**DoD：** 在同一真实 Release root 上检验缓存命中不改变 value/error/identity 和实盘资格，未证明缓存适用不能启用。

## 3. 核心新算法——保持 QVI，只换它的数值候选与严格认证（#96/#110/#56）

### 3.1 经济定义与双证书

共同固定的控制问题不变：

`V(S)=sup_{a∈A_adm(S)}Q(S,a)`，`S=(t,X,b,r)`，`T,g` 固定，模型 K 与真实账务同源。

**两个不同的量：**
- 对每条可实施候选续行策略 π_a，求 `L_{π_a}(S)≤J_{π_a}(S)≤Q(S,a)`。
- 对全部合法的 no-new-risk 策略类，求 `V_safe(S)≤U_safe(S)`。
- 当 `L_{π_a}>U_safe` 时，仅证明该动作在此 Release/状态/预算域比全部安全策略有更高的**模型内**条件净财富；尚不代表全合法域最优，更不代表真实世界必然盈利。
- 真正的全合法域 `scope_gap` 要另外证明 `sup_{a∉C}Q(S,a)−Q(S,chosen)` 的上界；不能把 `template_scope_upper`、候选内部差距或者“全部合法命令”的有限模板目录冒充它。

**首选验证法：** 生成元残差 + 可实施策略下界 + 安全超解；Keep/Cancel 成对耦合作为有严格边际分布的排序或差值验证辅助。#189 的“立即 g”是某个合法时刻可实施策略的弱下界，不是完整两动作共同随机驱动耦合。

### 3.2 解析财富分离（#58/#96，Proof A）

仍使用 `joint/wealth.rs::LinearWealth` 一次计奖：`dW=q_{-}dm+Σ signed_fill(m−p)−fees+funding+settled_cash`，精确账务 atoms 保持不变。只在连续 Mark 为适用鞅、q 可预测有界/可积、停时合法的子域，解析使用 `E∫q_{-}σdB=0`。价格条件 Fill、Mark displacement、资金费、强平、路径保证金及 T 后 g 不可从原 K 删去。把变换与现有奖励编译器的逐项恒等式、条件和反例写入 [MATHEMATICAL_ACCEPTANCE](MATHEMATICAL_ACCEPTANCE.md)。

### 3.3 同核可观察信息生成元（#96，Proof B 的输入）

#96 提供只读、版本化的 `JointGeneratorOnPotential` 接口（名称可由 owner 冻结），针对候选函数 H 返回带适用状态域与向外舍入的 `∂tH+G^aH+r^a` 区间；包含：Hawkes H^(θ) 指数衰减/mark 激发、Queue-Reactive baseline、无消息 Bayesian 生存、公共连续因子、隐藏/可见成交与交付、在途命令、请求/风险时钟、终端 g。避免离线写第二物理模型。对固定真实特征的指数核可用解析危险率；随机 Book/Mark 与有条件观测的部分必须使用一致 killed semigroup/弱期望算子，不能直接将冻结特征积分当全联合真值。

对首达 `wait_action_raw_on_mesh`，区分严格得到的 `weak-operator error on H`、总概率误差、财富/后验压缩与守卫变化；简单的正性/总质量=1 不等于连续算子认证；`local_error=None` 不能变为零。

### 3.4 生成元残差双界（#110 + #56，Proof B）

为有限授权的可实施 π_a 和所有安全动作集合建立验证用函数 `H_lower, H_upper`。在满足同核生成元域、冲量、终端 T/g、可积和非 Zeno/可选停止条件下，用 Dynkin/超鞅不等式界住：
`J_π−H = E[terminal discrepancy + ∫ residual dt + Σ impulse residual]`。
- **上界**：对全部安全动作及其合法可达边界的生成元/冲量检查，且含请求恢复的合法安全动作（或使用经证明的外逼近）。
- **下界**：仅需某条真实可实施 π_a，所有观察分支上的动作、延迟/失败/成本、请求和风险均与证书一致。
- 非紧凑状态价格扩散和 Hawkes 事件尾使用有证 Lyapunov 权函数/停时域外贡献；可利用现有 `expected_events_upper`、`count_power_upper`，**不能**凭 `ρ(B)<1` 假设路径上有限固定 λ_max。
- 对候选函数或 action pair 的共享噪声可在同一严格边际 K 下耦合；候选差值和安全最优上界必须分别有证。**小量检验**：首先只针对一个真实 flat→Post、已存在订单 Keep→Cancel 状态给出数值明确的误差来源及下/上界，证明比 `[−Ū_abs,Ū]` 实际更紧，再推广。
- **Fail closed**：没有域上界、缺退出尾、未知统计，输出 `Unknown`，不可只因为 residual point estimate 很小就标 `Certified`。

### 3.5 完整价量、DAG、δ 分组搜索（#110，Proof C）

以整数 atoms 和 `rules::quantity_domain`、`actions::authoritative_domain` 为权威；按动作类型 × bid/ask × tick 区间 × 合法 lot 区间 × 槽位 × ACK 依赖 DAG × review δ 区间构造覆盖的分组。候选优先从 #182 的 `q_min·2^k`、已有模板出发，但其他合法手数/价格/多层必须保留在未搜索分组中。利用真正保守的共享 Sweep 尾分布、资本/风险资源和合法松弛构造 `U(G)≥sup_{a∈G}Q(S,a)`，只有 `U(G)≤L_best` 才能剪枝。全合法域与已校准统计支持域分别输出；无法证明覆盖就明确 `scope_gap=Unknown`，不得默默裁掉大账户订单。

### 3.6 缓存、热路径和语义迁移（#109/#110/#91）

**新增容量阻断（#191）：** 东京真实 Shadow 已出现联合过滤分支超过 `maximum_branches=64`，涉及 pending 物理事件和扩散 atoms。#96 负责严格同核的后验表示/尾界与保留因果信息，#110 验证对值/路径证书的误差传播，#109/#111 记录源事件、分支数、ComputeDeadline 与实际 CPU/RSS；直接增限额、丢正质量分支、硬编码压缩都不等于解决问题。

每次公共/私有/计时事实实时推进 Core；300 Hz 仅指快速动作/证书求值能力，不降采样丢弃观察；根候选验证依赖 ModelRelease、T/g、账户、后验、版本、队列、请求/风险、在途真实状态的确切身份或有证状态 Tube。旧证书过时则重新求值、逾时不新增风险；保护动作不等待完整 QVI。只使用现有两个 crates、Rust 内存预分配、共享只读 Artifact 和必要增量更新；不要第二策略或以缓存冒充时间齐次经济终点。

## 4. 真实统计、路径风险和 g：与数值认证并列的 P0（#96/#58/#108）

- **Own Fill / No Fill / Partial / Cancel race / Markout**：冻结决策时模型/参数/后验/动作/观测覆盖身份，保留主动撤单条件删失；L2 不当作全市场 L3；公开市场 Hawkes 预测优秀不能授予真实自身成交未来经济资格。校准/置信集和真实动作支持域必须报告，有独立合法批准的学习订单也必须限资金/期限/损失/退出，不伪称普通正收益单。
- **Path first-passage**：#58 从真实逐仓余额/维持保证金/费用与隐藏未通知 Fill/官方 Mark 模型推导中途越界概率或其他**按 RiskMandate 明示**的风险度量；随机 Mark 扩散一般不能要求所有路径绝不越界，同时若委托确实要求零概率越界，应诚实停新单。现有 `PathRiskStatus::Clear` 只在已证明支持的全时域含义下能放行。
- **终端 g**：在固定 T 后取消全部已知与未知在途、ACK/部分成交/REST 核对、减仓、资金费、失联/失败/ADL/清算分支和处置超时，进行真实可清算价值估计；不能假设 g 一定在 dispose_until 前顺利关闭。真实故障分支无法证明时保留 Unknown。
- **交易条件**：Binance 实际账户 ISOLATED、AutoAddMargin=false、Maker=0、产品在目标地区和账户的许可、实时官方 minNotional/lot/tick/费率/档位/多窗口 ORDER_COUNT 必须再次验证。没有账户许可绝不部署 Real；东京 VPS 不是权限证明。

## 5. 统一开发顺序与可并行任务

| 波次 | 唯一 Owner | 文件所有权/确切交付 | 前置与关闭证据 |
|---|---|---|---|
| 0：合同冻结 | #107 + #56 | 修改权威文档和 Issue，锁定 K→Generator/Residual/PathCertificate/API、单位、时间、版本和字段，回收旧冲突描述 | 最新 main、独占文件 Owner；不误说已验证 |
| 1：安全 P0 | #110 `joint/qvi_runtime/window.rs`；#58 `risk.rs`；#54/#108 request 事实 | BudgetLeaf/WindowTail 全风险资格；即刻 g 可实施/同策略风险；服务器请求不确定时间；处置重复求解基线 | 四个 P0 的具体反例和 fail-closed 行为；可与其他 owner 隔离并行 |
| 2：数学原语 | #96 `joint/belief_qvi.rs`、`hawkes.rs`、`release_builder.rs`；#58 财富/风险；#56 独立证明 | 同源 observable generator/weak first-arrival operator、财富解析分离、残差证明的前提及高斯/Hawkes 尾界 | 同 K 与原联合核身份，局部误差逐项为 Known/Unknown |
| 3：QVI 算法 | #110 `qvi.rs`、`qvi_runtime.rs`、`window.rs`、`actions.rs`（跨 owner 提前冻结合同） | Candidate lower / safe upper / coupled advantage / 全价量动作组 & scope_gap / anytime 缓存 | 真实 BTCUSDC 有来源状态的具体误差表；不能空手勾选 |
| 4：资格与安全 | #96 统计+自身订单；#58 g/路径；#55 因果；#54 执行；#108 真实账户 | 完整成熟数据、未来动作经济不确定性、尾损/退出、UNKNOWN/全部订单保护 | 实质性 `risk_actions_qualified()` 逐动作共同支持证据；没有证据仍 Blocked |
| 5：性能 | #109 Reactor；#111 指标；#91 代码收敛；#112 Linux | 完整版本真实无发送 Shadow、分阶段 P99.9、Peak RSS、Backlog、缺模型原因及资源曲线 | 冻结 commit+Release+机器+配置+原始运行报告；未运行 => NotVerified |
| 6：授权真实 | #107 协调 #112/#54/#108/#111 | 合法账户及独立授权范围下的 Post-only→ACK/Fill→账务→Cancel/exit/UNKNOWN 安全闭环 | 所有 G0-G5 门通过；不以 50 美元或 PR 合并作为绕过理由 |

**并行 Owner 硬约束：** #96 独占 `belief_qvi/hawkes/parametric/release_builder`，#110 独占 `qvi*/window/actions`，#58 独占 `risk/wealth/ledger`，#54 独占 `execution/driver/WAL/fencing`，#55 独占 `session/stream/private input`，#109 独占 `daemon/main`，#111 独占 `runlog/stage_marks/learning_report`，#108 独占 `binance_account/auto_recovery/instrument`，#112 独占 `deploy/`，#91 独占 Cargo/旧代码清理且不得抢已占源码。#56 独立审计不直接占用其他 Owner 文件；#107 独占 README、docs 权威文本、AGENTS、Issue 调度、合并。文件交接必须走已冻结接口或 #107 串行集成。

## 6. 最小严格验收矩阵（Issue 关闭必须填写）

| 维度 | 证据 | 错误声明必须拒绝 |
|---|---|---|
| 数学 | 对同一真实 K、绝对 T/g 的 P0 证明和反例；Generator/弱首达残差/终端/尾部数值界及动作域 | “概率质量守恒=连续误差零”；“抽样差很小=严格误差”；“图截断=未来安全” |
| 经济 | `L_{π_a}`、`U_safe`、比较、政策身份、来源、各项误差及 `scope_gap` 单独报告 | “#189 是完整 pairwise coupling”；“平仓立即 g 必合法”；“模板上界=全域上界” |
| 统计 | 动作条件前瞻原始样本、删失/费用/Markout/退出、模型置信集及支持域 | “仅公单 Hawkes 似然好=Own Fill 合格” |
| 路径 | 首次越界、在途/隐成交、逐仓保证金、强平/ADL/退出失败与实际 Mandate 预算 | “某节点 Clear=之后全部 Clear”；“零仓位=无残单” |
| 协议 | 真正多窗口账本、per-kind command、服务器时间区间、保护 reserve、WAL-before-send | “一个 RemainingRequests 就精确代表全部恢复与安全命令” |
| 性能 | 实际最新 Linux 无发送 Shadow，分开 market events/s、decision eval/s、proposal/s、send/s、Fill/s；P99.9、CPU、RSS、backlog、deadline | “300Hz=300 orders/s”；“历史 Recorder latency=完整 Value latency” |
| 身份与部署 | HEAD/Artifact/Model/K/Value/T/g/账号/风险/账户时间/配置/日志 SHA；Shadow 明确无发送；Real 必须单独许可 | “代码有这一函数/PR 合并=通过 §16” |

证据状态必须用 `ProvenUnderAssumptions / NumericallyChecked / StatisticallySupported / LinuxMeasured / Unknown / NotVerified` 分开记录。同一 SHA 真实构建和审批之后才能关闭全部生产交付；单一数学子定理合并不代表整条 issue 完成。

## 7. 生产命令和运行纪律

仍使用 [OPERATIONS](OPERATIONS.md)、[deploy/README](../deploy/README.md) 的正式命令和配置生成器；不得在本路线图臆造子命令或对真实账户发请求。唯一允许的默认验收环境是**源自 Binance 真实行情的完整 hard no-send Shadow**。离线模型拟合、数学分析、手工 `cargo check`、`git diff --check` 只有实跑才计为证据；**不启动 CI、模拟 PnL、Paper、任何未经授权订单**。保护责任活跃时不能因为清理或部署停掉独立 watchdog。

## 8. 与 Issue 的准确关系

- #107 **唯一总体依赖与关闭裁定**；#110 **QVI/认证优势与动作域**；#96 **真实联合核/首达/参数化数量/真实自身订单统计**；#56 **独立数学命题与反例**；#58 **财富、自融资、随机路径风险、g**。
- #54 **真实发送、安全与请求成本/实际时间**；#108 **官方账户/时间/限额事实**；#55 **因果公共/私有观察**；#109 **单一 Shadow/Reactor/无发送**；#111 **真实学习与分段延迟/RSS**；#112 **Linux 发布/部署/保护验收**；#91 **代码收敛，等验证后的删除**。

**任何 Agent 开发 PR 必须在描述里写**：`base/main SHA`、Owner/独占文件、所依赖的 API、证明命题及单位、真实数据来源与假设、已执行的检查（未执行则 NotVerified）、新的 Unknown、是否触及热路径/风险/持久化、对应本路线图哪一项 DoD。合并后由 #107 更新进度，防止历史 Issue 文字把“已实现局部方法”冒充“完成”。

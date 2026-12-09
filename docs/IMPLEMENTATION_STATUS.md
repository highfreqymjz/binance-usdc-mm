# R4 当前实施交接（不是设计文档）

设计批准日期为 2026-12-06。2026-12-08 从 GitHub 核对 `main` 为 `76b21b2764988bfd412c258be7996ff1dcd1b550`，与本地 `remote-main` 的提交一致。本轮结果为该基线上的本地未提交工作树（A0 于 2026-12-08 在其上恢复完整编译与测试，见 A0 行）。唯一生产合同见 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)。

## 冻结计算接口（#485/#406）

以下合同沿用现有类型。估值使用 Trader 单调时钟上的决策切面 `now_ns`、共同复核边界 `H`、授权经营截止 `T` 和处置截止 `T_g`。交易所原生时间随事实保存，通过时钟证据转换为 Trader 时钟上的到达或生效支持。估值和发布以模型 SHA、WAL 水位与链哈希、估值切面哈希、授权哈希及快照有效区间绑定。缺少必要输入或适用版本时，估值返回 Unknown，实施状态记为 NotVerified。

| 计算段 | 冻结接口及单位 | 生产者 → 消费者 | 当前状态 |
|---|---|---|---|
| 市场状态 | `control::MarketState` 提供接收时钟上的 Hawkes `Memory`、按 `MarketLaw::features` 排列的协变量、覆盖与退化原因及真实聚合成交计数。Hawkes 时间为秒，成交标记数量为 lot。K3 读取当前连续且新鲜的已提交 `bookTicker`，以买卖价原子单位之和保存精确经济中间价 X。BBO、深度和成交流分别保留流身份、epoch、交易所时间和接收序号。 | `Engine` 的已提交市场事实 → `MarketState`、`ControlInputs`、`ExecutionBelief` 与 `KernelInput` | 类型和更新路径存在。完整真实流现场覆盖未验收。 |
| 执行状态 | `ExecutionBelief`/`OrderBelief`：订单代际、方向、价格 tick、剩余 lot、FIFO ahead 区间/分布、队列覆盖切面、成交和未决命令。命令时钟保留决策、发送、生效/回执支持，不把 ACK 往返时间当作单程延迟。 | 私有事实、深度和订单簿 → K2 `ExecutionBelief` → K3 联合核 | `ExecutionBelief` 有生产更新路径。联合核中的 FIFO 消耗、成交和命令生命周期转移（`joint_fill::Change::{RemoveAhead, Serve, ServeGeneration, Execution, Send, Apply, Receipt, Resolve}`）只在 `#[cfg(test)]` 中构造，生产 lib 编译器报告这些变体从未构造。**生产不可达，NotVerified。** |
| 经济核 | `KernelInput` 提供同一 cut 的 `MarketLaw`/`ExecutionLaw`、Hawkes 记忆与特征、Touch、评价时长（秒）及条件价格响应。`ReviewBoundary` 给出事前冻结的绝对 H（ns）。输出合同包括包含未决责任的终点测度 `P_a`、期间奖励 `r_a`、成交尾 `T_k`、成交与价格联合矩 `C_k = E[(X_H−X_t)1_{K≥k}]` 和双侧联合尾 `T_ij`。`P_a`、`T_k`、`T_ij` 无量纲，`C_k` 与 X 同量纲。 | K1/K2 → `InventoryReview`、`TerminalLaw` → K5/K7 | **阻塞（部分实现）。** Live 入口核对每行的 H、经营截止、cut 时钟和市场参数身份。已实现：(1) 公共节点在固定 Mark、无表外责任（`terminal_obligations_covered`）时投影，不再要求已结算或无自有价位；(2) `project_private_successors`：工作单（无在途命令）在每个公共分区内按队列移除律对前方量做二项稀释（速率在可见量 ≥ 前方量上取包络），对齐成交在本价按普通量 FIFO 服务 F=min(Q,max(V−A,0))，后继 BBO 含仍挂的自有单；未展开的二项尾质量保留为未识别尾部；(3) 后继无 X 而有库存或非结算状态时进入有界尾部，不再在下一步读取时使整行 Unknown；(4) 尾部对库存/剩余成交容量给出 X 现金区间与 E[N] 次临界证书风险界（`tail_bounds.rs`）；(5) 在途命令应答改用竞争风险时钟（各原因累计增量 + 共同生存分母 + 发布误差；无自有应答时按交易所规则保留结果支持，结构性无拒绝 Cancel 精确），删除旧实现中“在途 Cancel/Amend 一律放弃”和“份额×时钟 Fréchet”；(6) `TerminalLaw::economic_fill_tails` 在同一停止质量上给出 T_k、C_k、T_ij 及 EF/EF²/EFΔX/E[F_bF_a]；(7) 参考行接收显式 `RepresentativeCondition` 作为起始公共节点；(8) 在途命令应答作为显式竞争后继：公共分区质量乘各命令时钟在分区内的条件生存，各应答在每个面板 (a,b] 以原因增量 × 公共生存 × 另一侧生存发出，后继先做队列稀释再 `Resolve`（拒绝不变；Cancel 生效/Amend 终止移除；Post/Amend 安装价优于他人 touch 时 ahead=0，加入占用价位无加入律入尾部），后继 BBO 含自有单；节点 BBO 改为 cut 处他人 BBO（`others_bbo_at_cut`）；删除旧 `CommandReceipt`/`ReceiptBranch` 尾部收据机制及其租期简化，未读路径保留全部命令支持。未实现：触及偏移无幅度律（学习层只记方向计数），偏移后及无对齐标记成交后 X 不可点识别，按设计应改为 K1 条件响应 E[X_H|F_τ] 计价而非价格树；等待前序 ACK 的意图与欠回执状态仍整体进入尾部；在途侧的成交在应答前不可识别而进入尾部；按动作差误差优先细化未实现（仍按时间推进 + 预算尾部）；A3 尚未消费 `economic_fill_tails`；`ControlInputs` 端到端夹具已覆盖空仓、持仓、已有订单、双侧、部分成交、在途 Post（`end_to_end_tests`，有限预算）；前景/背景同值尚无专门核对；无限预算下空仓 cut 仍展开整棵公共树（>60s），有零暴露短路之前须依赖预算尾部。
| 经济目标 | `ValueVector` 携带 X 坐标净财富增量（USDC）、跳价前持仓的运行风险（USDC²）、请求数和资本占用（USDC·秒）。`OperatingConstraints::score` 按 (r_X=D_X-\mu R_X-\nu^\top c) 计分。`μ` 的单位为 1/USDC，`ν` 依次为 USDC/请求和 1/秒。账务、保证金和 Funding 使用真实 Official Mark M。 | `reward.rs`、`mark_risk.rs`、`terminal.rs` 与真实账户约束 → K3/K4/K6/K7 | 已识别路径使用真实 X 计算经济现金和风险。终端估值按同一分支计入起止 X 财富、净现金、路径风险和资源。T_g 的剩余责任继续沿有覆盖的结清路径累计。Learner 缺少从 T 到 T_g 的联合路径输入，非平仓终端生产估值为 Unknown。 |
| 参考价值 | K5/K6 以非负方式投影同核转移，传播固定参考策略在同一 X 目标下的 (V_X)。值对应共同 H，使用授权 T/T_g 及 G_X，并绑定策略、模型、约束价格、证据切面与适用误差。转移概率无量纲，奖励和价值区间均为 USDC。 | K3/K4 → `ReferenceState`/`ReferenceValue` → `ControlSnapshot` → K7 | **阻塞。** `compute_reference_values` 无生产调用者。每步复用源 cut，投影局限于库存与单侧订单，策略动作、市场与命令后继及 Funding 分段尚不完整。`LocalContinuation::validate` 拒绝候选参考表、`ProvisionalRenewal` 和 `LocalReview` 发布。 |
| 最终决策 | `Decision` 记录相同模型 SHA、快照、共同 H 下的动作优势区间、合法价量扫描覆盖和 Desired。由 `DecisionRecord` 保存实际差分计划、切面身份和发送证书。价格单位为 tick，数量为 lot，优势为 USDC，区间下界严格为正方可取得经济资格。 | K7 `optimize_live_quotes` → Core 的 Desired/Plan 差分与复验 → Connector durable Attempt/Send | 局部扫描和执行复验代码存在，由 `engine.rs` 调用 `optimize_live_quotes`。未认证（下界非正或联合状态开放）的赢家只记为 `numerical_unresolved`，Core 发送准入 `economic_admission_matches` 要求 `positive_economic_advantage`，不冒充证书。由于唯一可发布的连续证据是 `ExactSettledFlat`，且经济核与参考值阻塞，普通经济报价闭环 **阻塞**。 |
| 在线反馈 | 冻结预测绑定决策、订单代际、参数版本、证据切面、预测时刻与共同 H。真实成交、队列、命令、费用/Funding 和价格响应按原生身份、时钟和单位成熟后配对，删失单独记录。 | 已提交 Core/WAL 事件 → Trader `DecisionLabels` → 成熟标签与参数更新 | 已有真实学习和成熟处理。当前决策观察路径记录不可用预测，尚未把 K3/K7 新冻结预测写入相应的成熟队列。 |

本轮由一个 Codex 承担 A0 集成和复验。A0 负责 #485/#406、`engine.rs`、共享 `snapshot.rs`、共享 `joint/control.rs` 类型、`operating_report.rs` 测试夹具和本状态页。A1 负责 `kernel.rs` 与 `kernel/joint_fill.rs`，A2 负责 `inventory.rs` 与参考发布合同，A3 负责 `select.rs`，A4 在 A3 移交后负责 `select.rs` 的性能工作，A5 负责 `reward/mark_risk/quota/risk/terminal`，A6 负责 Trader 内 `model_lifecycle`，A7 独立只读核验。A0 协调共享格式及维持单一模型 SHA、共同 H、证据水位和授权 cut。本次工作树含 A1/A2/A3 已有改动和 A0/A5/A6 串行集成，24 个文件处于同一可写 checkout 的未提交状态，违反 AGENTS「每项任务一个独立 worktree、禁止共享可写 checkout」。合入前须按所有者拆分为独立分支/PR 并与当前 main 复核。

## #411 退役核对（NotVerified）

以 `f12323c5` 为设计基线。主要拆除在本地提交 `d012afa2`，下表也包含后续工作树修改。当前源码的编译与单元测试见 A0。退役回放及现场验收仍为 NotVerified。

| 退役项 | 当前生产消费者与待验证项 |
|---|---|
| 旧 SMDP、Volterra、Chebyshev 日历、首次穿越、自然周期、Howard、异时证书、库存值条带、旧队列覆盖发布、代表性记忆及再次出现的固定一秒步长参考原型和无效快照接线 | 资金可达库存晶格仍约束参考域，后台保留实际时间和内存预算。非终点共同 H 缺参考值时返回 Unknown。低维投影、同核 Markov Reward、仿射传播及参考发布仍待接管。 |
| WorkSettlement 提前结算、旧 Wait 重评延期、重复绝对评分、全域认证标志、独立 W/机会律、候选重复请求数、无消费者峰值资本及模型名义成交额累计与旧价位缓存 | 现有联合评分使用共同终点、真实命令计划、请求窗口和资本占用，Core 复验和发送围栏仍在。区间赢家和真实 Diff 仍待 R4 参考证据接管。 |
| 旧报价位势、独立成交后价格残差加项、合成私有成交、重复点风险、独立 Post 拒绝上界及旧价格诊断 | 共享经济原语提供精确半 tick X、Official Mark M、X−M 库存基差、自融资成交现金、跳价现金/风险与 Funding。K3 已识别 BBO 跳变及成交按路径顺序累计 X 现金和风险。运营窗口用连续已提交 BBO 跳变和跳变前签名库存累计 X 风险，覆盖不足时风险率为 Unknown。实时 X 权益与终端财富坐标观测均绑定已提交 BBO。终端继续责任统一返回 Unknown，直到非平仓的条件 X 续值及 T 至 T_g 联合处置/命令/Funding 证据实际接入。Official Mark 保留于权威账务、保证金及 Funding。 |
| 旧冻结预测、模型切换重估、永假刷新信号、学习兼容字段和跨费率表总额 | 保留实时学习、已提交事实切面和按实际费率表的费用残差。公开价格拟合直接使用有效折扣权重和数值资格，旧一单位权重门及缺权重兼容已移除。约束更新直接保留各自最后一次有效观测时刻，删除固定 256 个窗口的历史扫描。有既有标签时继续按真实成交、回报和入账费用成熟，新标签待同核可配对预测。没有未成熟标签时跳过旧逐事件成交缓存和公开成交扫描，仍结转待入账费用。 |
| 旧模型、学习和控制格式兼容路径 | 当前模型 schema 43、控制快照 schema 93、学习检查点 v16、Core/WAL 186。终端估值绑定授权、原始 cut、模型、证据水位、T/T_g、条件处置律及处置 Funding 日历。发布校验拒绝未认证的候选参考表与旧 LocalReview。同版恢复以及旧实例剩余额度交接仍须核验。 |
| K6 Poisson Post-touch 脚本与输出、合成延迟示例、旧标量奖励适配器及专用测试、手册中的旧授权措辞与无生产者指标 | 旧研究和交接见 [切换前固定版本](https://github.com/highfreqymjz/binance-usdc-mm/tree/b34f5f158f538f83f81fb77a9700b2366969ca9d/docs)。当前保留实际协议证据、`wal-verify` 和独立发送安全规约。[#408](https://github.com/highfreqymjz/binance-usdc-mm/issues/408) 的同版恢复和现场验收仍为 NotVerified。 |

## 当前任务（仅此表）

| 顺序/责任 | Issue | 交付 | 状态 |
|---|---|---|---|
| A0 | #485/#406 | 冻结接口、修正状态、完整编译 | 编译 PASS：基线 `76b21b27` + 工作树上 `cargo check --workspace --all-targets --locked` 通过，`cargo test --workspace --locked` 通过（exchange-connectors 26、mm-core 29，共 55 项）。修复 3 处：`OrderKey` 增加 `Hash`（`terminal.rs` 以其为 `HashMap` 键）；`learner.rs` 收入区间闭包补 `[i128; 2]` 类型；`operating_report.rs` 夹具按 Core 实际行为为平仓经营截止补 `disposal_settlement`，并新增缺失时 `checkpoint::encode` 拒绝的断言。无数学改动。剩余死代码警告即生产不可达证据：`joint_fill::Change` 成交/队列/命令变体、`TerminalLaw::states`、`MixtureScratch::interval`、`LocalContinuation::renewal_inputs_sha256`、`engine` 的 `local_review_inputs`/`normalized_valuation_facts`/`queue_position_limits`、`model_lifecycle/background.rs` 资源预算函数。测试只覆盖局部原语，不覆盖共同 H 联合核、参考值或 Live 闭环。生产覆盖、同版恢复和现场验收仍为 NotVerified。 |
| A1 | #407 A1 | 共同 H 实际条件经济核/终点状态/共享矩 | In progress，未完成，不得据此宣布 Markov Reward 完成。已完成见上「经济核」行 (1)–(7)，新增数值核对 21 项（tail_bounds 2、private 7、private_projection 3、应答后继 2、端到端 4、fill tails 1，另保留原 joint_fill 测试）。跨所有者接口：`KernelInput.market_support` 与 `core_joint_tail_economics` 签名变化在 A3 `select.rs` 两处最小接线；`economic_reference_review_from` 需要 `RepresentativeCondition`，A2 `inventory.rs` 暂以 `cut_market_condition` 传入 cut 自身条件（A2 须提供代表条件轴与市场投影权重，`terminal_state_to_reference_state` 仍拒绝 market≠0 后继）。阻塞/待办：A6 学习层发布触及偏移幅度条件律；K1 条件响应计价接入路径经济；等待意图/欠回执状态投影；动作差优先细化；A3 采用共享尾部；前景/背景同值核对；空仓零暴露短路（性能，可交 A4）。 |
| A5 | #410 | 统一现金、路径风险、资本/额度、真实终端义务 | NotVerified。共享原语使用精确半 tick 的 BBO X 和独立的 Official Mark M，按路径累计逐笔净成交现金、Funding、跳价前库存风险及资本秒。K3 分支分别保留完整 BBO 价对和原生精度 M，保证金及固定 Mark 的剩余支持读取分支 M。Funding 日历保留原生结算毫秒和决策时钟支持，当前源码 K3 与终端共用 Regular/Special 的入账身份和重复校验；按最新 crypto-only 范围，Special 前瞻部分待退役，历史与实际现金核账保留。终端在有序 (T,T_g] 事件上累计经济量并核对 X/M 位势转换。T_g 后的残余库存、交易、现金和命令责任沿同一联合分支累计至有覆盖的结清点。终端价值按 T 的完整开场条件及模型、授权、WAL、切面和 T/T_g 查找，资金可达域由 Core 的真实账户及未决责任确定，终端表缺行只影响能到达该状态的参考行。终端路径从 T 的完整请求账本出发，撤单和 Reduce 复用 Core 的同一准入和扣账，保留已用额度、在途扣账、窗口基线和回报反映。联合核与终端路径使用 Core 订单 ID 和代际标识成交、撤改和私有回报，区分改价生效、拒单、改价撤销及交易所终止的生效和核账。Core、K3 和终端共用已识别工作状态的保证金占用。参考资金跳跃与预测日历按原生结算身份核对。成交费用按账本成交 ID 承接，已计提费用只补记差额，迟到费用可单独延续过 T_g。实际终端组合在 T 和 T_g 留存未结费用的成交 ID，实际核账以原生金额及账本精度计算。实际截止观测等待连续 BBO 越过截止窗口并核对同组成交与费用。收入报告依赖完整分页、证据摘要和核账，跨截止时钟支持的收入保留有符号区间。终端路径可承接已在 T 前计入估值的 Funding，凭有归属证据的私有收入 ID 去重并补记差额。带最终私有入账的期间结算在全路径只记一次。未结清的 Funding 可跨 T_g。Core 独立保存 T 后首个完全核账平仓的 WAL 锚点，即使经营报告已在残余库存状态截止。Learner 同一连续观测路径分别冻结截止和最终平仓风险，独立保留平仓前请求尝试与已提交资本占用积分；未观测或不确定的资本时间仍为 Unknown。当前 Learner 仅确认收入报告时钟，仍缺把公开结算与私有收入 ID 绑定的生产证据。K3 尚未提供完整 T 终态条件，Learner 尚无联合处置及结清路径，生产 Live 非平仓终态仍为 Unknown。 |
| A6 | #409 A6 | 四项真实反馈及同核预测消费者 | NotVerified。待将 K3/K7 的冻结预测按决策身份送入成熟队列，并以覆盖合格的真实标签核验。 |
| A2 | #407 A2 | 低维参考、固定策略 Markov Reward、仿射组合及局部读取 | Blocked。无生产调用者。参考核仍复用源切面的时间和市场条件，固定参考策略与完整状态坐标未实现。Funding 分段拒绝，参考候选不可发布。当前工作树已完整编译，但没有 A2 数值验证或测试。 |
| A3 | #407 A3 | 唯一 Rollout、局部赢家、双侧价量、Diff/补单 | NotVerified：局部扫描/复验代码存在；依赖 A2 有效共同参考值，完整目标路径未验证 |
| A4 | #409 A4 | 非阻塞发布、实际共享/资源/延迟 | NotVerified：当前源码存在未调用资源预算/记账代码；实际资源与延迟验收未记录 |
| A7及所有者 | #411 | 接管后退役、独立核验 | NotVerified |
| A7 | #408 | 全部前置、明确批准后同版现场 | NotVerified |

当前工作树完整编译和单元测试结果见 A0 行。release 构建与同版恢复未运行。终端联合处置、参考价值与同核决策仍待生产接通。

#410 的 K3 已识别转移用净成交现金、Funding 及转移两端的持仓和 Official Mark 独立核对 X 财富变动。累计交易现金属于分支状态，保留其与后继订单和库存的依赖。终端减仓与 Core 复用同一 IOC 限价及市价选单规则。准备阶段读取处置方向的 canonical depth，尝试阶段重新核对可减库存并扣保护额度。未发准备单可撤销并可跨过截止进入后续核账。终端校验使用有正概率支持的分支中最晚的已覆盖结清点。Core 在该点之前逐笔核对官方常规 Funding 日历，终端分支按原生结算身份、时钟支持和有符号费率核对结算事件，请求上界覆盖同一时间范围。维护者已将产品范围限定为原生加密资产永续，Special Funding 前瞻模型不再是验收要求；#410/#411 待实际删除其预测分支/状态/日历资格，保留已经发生的真实现金和历史身份。此为设计范围变更，源码退役尚未验证。实际截止观测在迟到费用入账前保留原组成交路径，证据中断或永久账务错误使该观测不可用。

## 更新规则

每个完成的工作包仅在此页顶部写一条当前交接：基线→结果 SHA/PR、负责文件、真实消费者、已证条件/误差、删除项、当前阻塞、下一可执行操作及 PASS/FAIL/NotVerified。旧记录由 Git 历史保存，勿累计成长篇设计文档。现场证据在 #408 与 #485 绑定实际版本。

# 多 Agent 并行实施与唯一所有权计划（2026-11-16）

> 组织与执行文档，不改变 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md) 的数学、经济或安全合同。唯一完成裁定是 §16 + [总控 #107](https://github.com/highfreqymjz/binance-usdc-mm/issues/107)。开发可并行、短 PR 可分批集成，但没有可独立宣称生产完整的简化产品。

## 0. 统一基线与不得逾越的约束

- 起始审查：main 00cde1428e5fb771acdcb0cf405b1c7ddabd004c；文档更新提交 3e81256721150f5a69fd67df18d5b8d517a2b0f3。**Agent 开工必须重新获取最新 main/PR/Issue 和实际 SHA**，以上 SHA 仅为本次文档组织时的来源身份。
- #145 fix/math-a1-d2 尚未合并，已同时修改 qvi.rs、qvi_runtime.rs、release_builder.rs、session.rs、engine.rs 等。任何 Agent 不得假定其内容已在 main；有重叠文件时先由 #107 决定 PR 串行顺序、rebase 与合并，不能互相 cherry-pick 过期版本。
- 唯一生产产品：两个 crate mm-core 与 exchange-connectors；一个联合 K、同一 b(Z,Θ)、一个净财富 Bellman/QVI、固定绝对 T/g、一个实际订单 FSM/WAL，Shadow/Real 两种模式。Maker=0 等真实权限、真实资金学习授权、真实账户/交易所协议是额外准入，不得通过代码或 Issue 自动放开。
- 不新增 CI/Actions、Replay/Paper、自制假撮合、模拟利润、第三 crate 或第二经济策略。允许设计 §14.3 限定的确定性 Core/协议/WAL 必要检查及真实目标 Linux Shadow/账户安全验收。不运行不请求的 CI；无目标环境时标 NotVerified。
- **每个文件只有一个同时写入的 Agent。** 共用 Schema/API 先约定契约和签名，调用方 Agent 可以先在自己的路径做适配，但不得私改归属方的文件。共享文件改变需先通知 #107；单个 PR 不同时做数学重建、文件搬迁和 WAL schema 迁移。

## 1. 当前源代码事实与完成状态

| 已有实现，不要重做 | 尚需证明、集成或实测 |
|---|---|
| 两个 crate、Canonical/FSM/WAL、Shadow/Real/Watchdog 安装器与独立租约 Fencing Term | Real launcher private 语义与 Core 一致性；目标机完整 QVI Shadow 和真实保护链证据 |
| Risk/Routine/Safety WAL 分类、Group Commit、Raw→Core durable barrier | 全链路尾延迟；必要时在保持一致语义下有界异步 WAL，不能无条件跳过安全 durable |
| binance_account::binance_mode() 检查 one-way/single-asset/ISOLATED/isAutoAddMargin=false；auto_recovery::Proof 进行账户查询 | 运行中外部改变账户配置/保证金币种后的新鲜度失效与保护性安全验收 |
| 有限 Joint Bayesian、生存过滤、A1–D2 PR #145 的共同网格/隐藏生效/成交配对/多间距局部修复 | 全因果观察与执行闭合、未通知 Fill 无冻结更新、参数 β 记忆、统计真实支持和模型误差 |
| Fixed T QVI、V/Ŵ/Û、部分错误账本、Real Action Evidence | 动作域外 scope gap、完整多档多量状态表示、随机步误差、退出价值、数学证书和真实账户预测资格 |
| 状态克隆保证事务语义，Value/Artifact 缓存已存在 | State::clone 对大 Artifact 可能深复制；采用共享不可变模型并验证持久格式语义 |

这些是本次源码审查，**并非**目标 Linux 或真实交易已验证。

## 2. 所有权矩阵：一条 Issue 一位 Lead Agent

| Agent/Issue | 唯一主责路径（同一时间可写） | 依赖/禁止 |
|---|---|---|
| A — #91 Code Ownership & Performance | mm-core/src/engine.rs 的不可变 Artifact 所有权/状态事务边界；Cargo/AGENTS/legacy 清理（只对已证实废弃对象） | #145 touching engine.rs 时必须先串行合并；保持 WAL/checkpoint 兼容；不要改 QVI 数学 |
| B — #108 ExchangeFacts | exchange-connectors/src/{auto_recovery,binance_account,instrument,fees,rest,protocol/metadata}.rs，适用协议规则与真实账户事实 | 不改 session.rs、execution.rs、joint；与 #54 共享账户能力只通过类型/契约 |
| C — #55 Canonical Observation | exchange-connectors/src/{session,market,private,stream}.rs 与公共/私有观察边界；mm-core 的 canonical 消息契约由 #107 协商 | #145 touching session.rs 必须串行；不在 Connector 实现第二物理 Fill/Wealth 模型 |
| D — #96 Joint Kernel & Statistics | mm-core/src/joint/{hawkes,belief_qvi,parametric,fitting,latency,queue_lift,...}；exchange-connectors/src/{release_builder,release_calibration,training_export}.rs 的模型生成接口 | **独占 release_builder.rs**；#110/#58 不同时写 Builder；#145 同文件先集成 |
| E — #110 QVI & Numerics | mm-core/src/joint/{qvi,qvi_runtime,compile,controller}.rs（与 #96 按 API 先签订 JointKernel→QVI 接口） | 不改 release_builder.rs/session.rs；与 #145 qvi 改动先串行；不得以候选内界冒充 scope gap |
| F — #58 Wealth & Path Risk | mm-core/src/{ledger,risk,rules}.rs 与 joint 经济/终端财富规范，必要经济事件 API 由 #96/#110 实现 | 不直接写 Builder、qvi.rs 或 driver；有争议字段由 #107 决定所有者 |
| G — #54 Execution & Safety | mm-core/src/{journal,fencing,handoff,recovery}.rs；exchange-connectors/src/{execution,driver,watchdog,reconcile}.rs；Real 运行安全字段 | 不改 auto_recovery.rs 账户模式或 session.rs 观察；未经授权不得触发网络发送 |
| H — #111 Evidence & Performance | exchange-connectors/src/{runlog,learning_store,learning_report,stage_marks,evidence_report}.rs | 不改 WAL 恢复主链；长期真实学习证据不能受 60s 日志影响 |
| I — #109 Shadow & Runtime | exchange-connectors/src/{daemon,main,service,status_server}.rs 的唯一 Reactor/Shadow 入口 | 与 #55 的 Session/协议同步接口；不改独立发送/Watchdog；
| J — #112 Release & Deployment | deploy/bin/*、deploy/systemd/*、deploy/README.md，Linux build/release/install/activation | 独占 deploy 路径；不假设现有 Real 已获账户授权，不在 Real 热主机编译 |
| K — #56 Mathematical/Verification | 数学证明与必要实现不变量检查清单、Mathematica 原始证明产物、docs 数学证据引用；只读核对其他 Agent 代码 | 若发现代码错误，向对应 owner 发可复现反例与修复合同，禁止直接占用 qvi.rs 等 owner 文件 |
| L — #107 Integration & Acceptance | docs/FINAL_SYSTEM_DESIGN.md、docs/IMPLEMENTATION_STATUS.md、docs/AGENT_IMPLEMENTATION_PLAN.md、docs/OPERATIONS.md、README.md、AGENTS.md、GitHub Issue 总控 | 唯一交叉集成/PR 顺序、状态判断和 §16 完成裁定者；不可用 merge 代替验收 |

**实际人数少于 12 时按边界合并职责；人数多时同一个路径仍只有一个写入者。** 文件表不是要求新增同名模块；路径不存在时遵守现有文件实际结构，先列出调用/迁移/删除映射。不同 Agent 若必须修改相同文件，先提交纯契约 PR 由 #107 合并，再顺序提交最小调用方适配。

## 3. 并行批次与依赖门槛（不是分期可上市产品）

### Parallel Batch A — 立即可开展、无需等待新联合模型
- #91：隔离不可变 Artifact/Value 深拷贝，保留 State::clone 事务并验证 Serialize/Checkpoint/WAL 身份；只做一个行为保持 PR。**与 #145 的 engine.rs 重叠，需在 #145 合并或移交所有权之后开始写入。**
- #108：完成真实 ExchangeFacts 来源、有效性、账户模式/保证金币种与 auto-add margin 运行中变更失效；避免重复实现现有 binance_mode。
- #54：确认/修 Real launcher 启动契约需将 launcher 更改交 #112；本 Agent 独立完成 Journal/Fencing/UNKNOWN/远端请求核账的设计与安全界，当前保护能力不能自动当成功。
- #111：60 秒 Debug、长久学习证据恢复与分段尾延迟；无新 WAL 格式时可独立推进。
- #112：不可变发布 identity、启动器/系统服务/Shadow no-send 能力检查；不接通或触发真实风险。
- #56：数学前提与反例证明、发布必要不变量规范，不要求目标账户/真实下单。

### Parallel Batch B — API 冻结后可并行开发
- #96 与 #55 协商 CanonicalObservation → JointKernel 的真实时间、消息年龄、批次身份、未通知 Fill/队列后验语义，并由 #96 唯一定义 K、#55 只做观察翻译；随后两者可并行。
- #96 与 #110 协商 JointKernel/InformationModel 状态、合法 Action、对应 RiskResource、终端 G_g 和版本/数值误差结构；数据合同合并后各自只改负责路径。
- #58 可以并行完成自融资账户/路径风险/退出分支合同，向 #96/#110 提供唯一财富事件接口而不同时修改 Builder。
- #109 可以在 #55 的 Canonical 接口冻结后独立完善唯一 Shadow Reactor/状态，只读运行仍能报告 ModelUnavailable。

### Batch C — 串行集成与真实目标机
- 由 #107 按接口版本合并 #145 与 A/B PR；跨模块更改检查旧新后验/Value/T/g、一致 Hash、UNKNOWN/期限和所有保护权。
- #96/#110 完成固定绝对 T/g 的全部候选和数学证书；#56 审查定理、随机事件误差、动作内逼近、CVaR 区分、后验连续性；#58 完成财富风险合同；#111 输出统计与性能。
- #112 发布兼容 Linux 的锁定二进制 + ModelRelease，目标机运行**完整无发送 Shadow**，记录真实行情、水位、模型资格、RSS/节点/耗时/P99.9/失败原因。
- #54 和 #108 在受授权账户只读/必要保护检查中验证真实规则、费用、订单/账户恢复；Real 使用真实资金/学习订单必须独立用户授权。经济表现不能从 Shadow 产生。
- #107 逐项复查 §16，全项有证据后才关闭总控。任何一项 Unknown 保留 open；不允许用缩小订单 lots/档数或默认固定参数“让它通过”。

## 4. 统一 API 冻结点：多 Agent 必须交付的四份签名

1. **CanonicalObservation (owner #55, consumer #96/#109):** source/epoch/receive monotonic/exchange-time semantics, event-id/aggTrade trade range, raw-evidence hash, L2 coverage, private/account overlap, incomplete/tied event order and source gap. 不能前视或把 L2 当 L3。
2. **JointKernel (owner #96, consumer #110/#58):** S=(t,X,b,r) augmented H^(θ), active/inflight orders and latent phase; conditional transitions for shared sweep/price/partial Fill, no-message survival, private notification and path risk/wealth. 不能把无消息当 0 变化；不能让 Connector 同时维护第二份物理 Fill law。
3. **QVIValueRelease (owner #110, consumer #54/#109/#112):** fixed T/g, legal full-order candidate/action, consistent V/Ŵ/Û, internal error vs external scope gap and unknown, release domain/time/hash, on-line qualified action/readiness and no-new-risk result, immutable Arc/clone semantics.
4. **DurableIntent & Authority (owner #54, consumer #109/#112):** exact state/fact/wal seq/order id/generation/authority term/expiry and cancellation path, independent Watchdog takeover and remote UNKNOWN reconcile; no external send until required facts/intent durable, then latest revalidation.

Shared API 改动由 owner 提交签名说明和最小代码提交；另一个 Agent 使用明确合并后的 commit SHA 适配，不能同时在两个 PR 中各自改同一个定义。

## 5. 数学验收矩阵（全部须标证明身份/前提/失败模式）

- M1 §3.4：每 θ 的 H^(θ) 与静默期 dp/dt 同生成元；观测 arrival/batch 和无消息不双计；旧 β 不复用 Memory。
- M2 §5.1：μ 在全认证状态域一致有界、非负激发与 ρ(B̄)<1；非爆炸、事件计数与联合平稳性不同证书。
- M3 §4.3：静态预承诺 CVaR 与动态嵌套风险分开；没有正式风险授权不扩 CVaR 网格。
- M4 §7.4：随机 N_π(T) 的期望误差累计；动作内逼近只证明可实施，scope gap 独立；冲量时机和不同 m_a 的误差。
- M5 §7.2：信念依赖动作域的非凸性反例；只有有效可实施域上的 Q upper/lower 才可动作剪枝。
- B1/B2/B3：完整多档多数量与联合部分成交、未通知/在途/取消/私有延迟的单一因果 Markov 观察法，不能靠冻结 Session 创造缺失后验。
- D1/D2：首次风险越界、强平/ADL、库存与价格相关性、失败/延期终端 G_g；有限假设不存在真实保守界时不得把金额 0 或估计当证明。
- A1–A4/C1–C3：算子一致、有限生成元跳跃、稀疏/统计/后验压缩与长期重过滤、停止后退出价值、参数网格有效范围。证明数学算子、Rust 实现和 Binance 真实模型资格分别列证据。
- Result taxonomy：ProvenUnderAssumptions / NumericallyChecked / StatisticallySupported / Unknown；任何一条“Unknown”不可替代为已认证盈利。

## 6. 工程验收包：每个 Agent 的 PR 必须交付

把下列内容放到 PR 描述和相关 Issue，不能只说 done：

| 字段 | 内容 |
|---|---|
| Identity | Base/head SHA，改动文件、model/release/contract hash，目标 design § |
| Ownership | 唯一 owner，冻结 API 版本，调用方/迁移/删除清单 |
| Invariant | 原有财务/订单/持久/权限不变量，新增或修复的具体反例 |
| Calculations | 数学假设/界及其单位/域；数值误差源是理论界还是采样差异 |
| Data | 原始真实来源及事件/账户/费率水位，时间外预测/删失/授权 |
| Performance | 实际测过才填 host/CPU/Peak RSS/stage P50/P99/P99.9；未测 NotVerified |
| Release | 同 T/g、Model/Belief/Value、持久恢复身份一致；实际服务器只读 Shadow |
| Failure | 任意未知→ModelUnavailable/DecisionUnidentified/OutOfDomain/AuthorizationDenied/Unclean，保护性责任独立 |
| Scope | 仅改该 Issue 的路径，其他 Issue 的阻断链接；不把部分完成宣告为完成 |

## 7. 启动给 Agent 的固定指令模板

> 阅读 main 最新 FINAL_SYSTEM_DESIGN.md、AGENT_IMPLEMENTATION_PLAN.md 和你负责的 Issue；列出已实现/缺失/遗留、当前 SHA、确切自己要修改的文件、与 #145 及其他 Agent 冲突。只修改所有权矩阵归你的文件，必要共享接口先交给 #107 决定并合并。完成该 Issue 对应的**最终产品**能力，不能以简化模型、单手/固定 TTL 或没有证明的代理误差充当完成。使用现有 Core/真实 Binance 事实与最小必要确定性检查，不运行 CI/策略模拟/真实下单。PR 报告源码、证明/证据、目标 Linux 验收状态和剩余 Unknown。未做到就不要关闭 Issue。

## 8. 故障、权限和未解问题

- 目标东京服务器没有在此文档维护者会话中直接提供 SSH/API 或私有运行证据；部署 Agent 必须从服务器/授权只读接口获取最新 SHA、ModelRelease/状态、QVI Peak RSS、CPU/消息队列水位、真实延迟、账户/配置，并注明来源；不存在的证据不能凭 GitHub/Slack 推定。
- 目前不能保证“任意合法多档×连续后验×完整动作”在 2 vCPU/1.9GB 上闭合；需计算 Catalog/Posterior/Value 复杂度和可证明压缩，再测目标环境。无法实现时标明确 blocker 和候选外 Unknown，不能偷偷换成简化策略。
- 不以构建、Issue 完成、MathSupported 或无发送 Shadow 的成功自动授予 Real 权限。用户必须独立批准账户、运行地区/交易所许可、资金、风险、学习订单和退出 g。

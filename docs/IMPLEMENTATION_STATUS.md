# 实施状态与证据分级（2026-11-17）

> **当前有效审查快照（2026-11-18 UTC；main `e0db93128c94`）**：本页旧 §1–§6 中的 `9e10329e`、旧 PR #145 及历史路径/状态均是**当时的快照**，不能用作当前完成或生产准入判断。完整可执行 DoD 见 [Certified QVI Roadmap](CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md)；当前唯一经济规范见 [FINAL_SYSTEM_DESIGN](FINAL_SYSTEM_DESIGN.md) §20。此次更新为文档/Issue 调度，不代表本次进行了 Rust 构建、CI、东京 Shadow 或下单。
>
> **源码已合并局部：** #180 Full/Restricted 共享图；#184 BudgetLeaf 仅有保守价值包络；#182 资本归一化 `q_min·2^k` 优先候选；#188 分清 `template_scope_upper` 与全合法 `scope_gap` 并增加真实分类型 root request admission；#189 仅在 resolved-flat 闭包下 `V_safe=0` 且对部分干预加入合法立即 g 的条件性下界；最新 `e0db931` 为 request-axis/schema 4 修复。**仍未解决**：预算叶子和窗口尾的未来路径风险、提前 g 的合法性/同策略风险、服务器时间区间和安全策略请求恢复上界方向、#189 循环重复求解 g 的潜在延迟、首达连续误差、Generator Residual、安全上界/可行下界、全价量/动作组覆盖、Own Fill 统计、ADL/失败退出及最新 Shadow P99.9/RSS。`risk_actions_qualified()` 仍阻止普通新增风险。全部相关 Issue 保持 OPEN。
>

唯一目标规范为 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)；文件所有权见 [AGENT_IMPLEMENTATION_PLAN.md](AGENT_IMPLEMENTATION_PLAN.md)，总控 #107。本页记录当前实现和已取得证据，不改变设计，不授予真实账户交易权限。

## 1. 代码身份与交付结论

- 历史集成基线为 main `9e10329e`（2026-11-18，PR #182 已合并）。
- **2026-11-17/18 新增（#160–#182）**：
  - 已认证：Ū（#166–#168）；根节点 Q 的认证包络（#175，宽）；候选外缺口的根上界（#172）。
  - 风险与执行：强制平仓事实停机（#173）；r 来自 Engine（#169/#170）；T 后处置在资金费结算前结束（#165）。
  - 统计：Ville 前瞻比较工具（#176）。
  - 东京 Shadow 实测发现并修复：
    - continuation bound 和模型/内核/处置版本的逐事件重算（#177/#178）；
    - 静默时间越过在途帧的竞态（#179）；
    - `consumed` 列表无界增长导致几分钟后停机（#181）；
    - 决策超出算力预算改为只影响这一次决策，记为 ComputeDeadline（#181）。
  - 共享 Full/Restricted 稀疏图（#180）；资本归一化的候选数量 q_min·2^k 取代固定数量表（#182）；它只是优先候选生成器，[q_min, q_max] 内其余整数手数未评估，不声称数量最优。
- **东京实测（BTCUSDC，2 vCPU/1.9 GB）**：
  - 正式流水线 release-plan → calibrate → build → verify 可在目标机上完成：build 约 9 s/166 MB，verify 约 22 s/990 MB；verify 与 Shadow 同时运行会 OOM。
  - Shadow 能接入全部公开源并推进联合后验。
  - 60 s 和 10 s 窗口下，决策求解都超过 20 万个状态（组合爆炸来自约 16 个动作 × 约 20 个观测标签/步 × 末端处置求解）。目前没有可报告的 Receive→Proposal P99.9。
- **2026-11-17 剩余缺口（对应总控 #107 与 Jacky 的清单，均未闭合）：**
  1. 一般连续 t/X/b/r 价值：rooted window 已从实际后验求解，但窗口末端上界所需的价值增长率 U 未认证（`joint_window_continuation_rate`）。
  1b. 价值增长率 U 的证明进度：已实现并认证 `hawkes::Memory::expected_events_upper`，即任意协变量与控制下 [W, W+τ] 的期望事件数 ≤ (I−B)⁻¹(cap·τ + Σ A·h/β)（簇表示 + 稳定性见证 w 的 Neumann 级数界，全程向上舍入）。未闭合的另一半：每个成交事件的财富 W_ij = v·lots·side·(m − p) 依赖订单价与 mark 的距离，模型中该距离（OU 边际 + 盘口/mark 差）没有确定上界且与强度相关，所以需要 Hawkes 二阶矩或经证明的支持域约束（例如在线强制的 |mark − touch| 上界及其在模型路径上的保持）。在此之前 `value_rate_upper` 保持 None。
  2. 总误差证书：联合等待算子 `local_error` 仍为 None，`finite_operator_errors_complete` 为 false；连续到达积分、算子分裂、后验压缩、截断与终端误差未形成证书。
  3. 完整合法动作域：已有命令全排序、ACK 依赖 DAG、换侧 Cancel→Post、已识别 Reduce 和复核计划 δ=D/2^k；仍受已校准价量与模板支持限制，未来多波、一般跨订单依赖、多档多量完整覆盖未证。
  - 成对动作差（#110 A，MATHEMATICAL_ACCEPTANCE §16）：已解决的空仓状态下 V_safe = 0 精确成立；风险干预的下界再取 r + J_g(S′) − ε_g（立即处置耦合）。Keep vs Cancel 的耦合下界和成交后被动平仓仍为 Unknown，依赖认证首达算子。请求额度轴改为每条命令消耗一个“各类命令成本向量的逐维最大值”单位，撤单和减仓也计入（#187）。
  4. 候选外绝对 Q 上界：全合法域 scope gap 为 Unknown；`template_scope_upper` 只覆盖执行模板内的动作（#172），不得当作全域 scope gap。
  5. 同核随机路径风险：
     - 已完成：确定性包络；逐仓无跳跃段保证金律（#159）；成交后由账户推送重新观测保证金（#164）；r 由 Engine 的 continuous_resources 强制连续（#169/#170）。
     - 全仓不在合同内：`binance_account.rs` 在账户层强制要求 `marginType=ISOLATED` 且 `isAutoAddMargin=false`，全仓账户直接拒绝，所以不需要全仓律。
     - 强平：逐仓且关闭自动追加保证金时，交易所强平最多吞掉该仓位的逐仓权益；强平只在保证金缓冲 ≤0 时触发，此时权益 ≤ 维持保证金。所以相对 mark 计价财富的强平损失 ∈ [0, MM(|q|·m)]。rooted window 的新增风险门控已要求所有可达分支 PathRiskStatus::Clear（不可能越界），所以被放行的动作路径上不存在强平。
     - ADL 仍为 Unknown（`joint_adl_and_exit_branches`）：Binance 只公开了"保险基金不能接管时按排名自动减仓"，没有公开 ADL 的结算价格规则，不能定界其财富影响。
     - 未闭合：一般随机首次越界（非确定性段）、极端跳跃、未通知成交的风险。
  1c. 价值增长率 U：已认证（#166–#168，MATHEMATICAL_ACCEPTANCE §14）。东京真实发布上，`joint_window_continuation_rate` 已不在 Unknown 列表中。
  6. 完整 T 后处置 G_g：CancelPending/UNKNOWN、部分成交、失联、退出失败、延迟费用/Funding、强平/ADL 结局未完整建模。
  7. 真实动作预测与普通新增风险资格：缺真实自身订单的时间外验证、动作支持与置信范围。
  8. 后验与价值的完整迁移认证：任意缺失历史、表示/支持域变化下的活动订单、后验、风险资源与同 T/g 价值迁移未完成。
  9. 真实验收（不能由代码或合并代替）：最新完整 Linux Decision Shadow、Receive→Proposal P99.9 ≤5ms 与 Receive→Authorized Send P99.9 ≤10ms、峰值内存、WAL/UNKNOWN/Fencing/Watchdog/deadman/全面撤单与核账实测、目标账户费率/资金/仓位/保证金/私有订单闭环（需用户另行授权）。
  10. 数学与实现验收：Kani/TLA 文件为未验证工作；历史测试/fixture 仍引用旧接口，Dense 诊断仍在。
- PR #145 已关闭，其已采用改动已随此前集成进入 main；它不再是待合并冲突。关闭该历史 PR 不表示其全部数学前提已经证明。
- **最终设计 §16 尚未全部闭合。** 联合核、固定 T/g、有限可计算续值、事实/账务/恢复和发布保护已实质改进；连续域、未来统计/动作支持、完整路径风险、一般退出以及最新目标机与经济证据仍有明确缺口。
- 已推送 `5047844` 修复连续演化接线；随后 Artifact 派生缓存改为父对象私有、任意可变借用统一失效，证据见 [缓存核验](evidence/2026-11-16-artifact-cache-checks.md)。
- **2026-11-17 连续域求值（#107 第 1 项）**：生成的联合 Release 改为 `JointRuntime.rooted_window`。每次决策从**实际在线后验**出发，用同一 K 求解固定 T 的窗口 [t, min(t+H, T)]，T 后仍接同一处置政策 g 直到 `dispose_until`。在线不再用种子图做逐位精确的 (time, chart) 查表，任意 t/X/b/r 都是合法的窗口根，发布时也不再展开种子到 T 的整张图。窗口末端 W<T 的继续值区间为 [J_g(W,S), J_g(W,S)+U(T−W)]：J_g 为立即按 g 处置的价值（可行策略，所以是下界）。U 是价值累积速率的认证上界，尚未取得时误差记为 Unknown（`joint_window_continuation_rate`），门控因此不放行新增风险。安装时，若种子和账户都没有隐藏执行状态，用种子 Θ 先验加当前真实已知投影初始化；有订单、在途命令或待通知成交时，仍要求精确种子或历史重过滤。
- **2026-11-17 复核计划进入动作（#107 第 3 项的一部分）**：rooted window 中每个等待流以 δ = D/2^k（D 为最长复核，k≥0，δ ≥ 发布的 `minimum_review_seconds`）的多个复核计划同时进入 Bellman 最大化；下一次决策取观察、δ、T 中最早者，`next_review` 来自被选的 δ（干预后取干预后状态上的最优等待计划）。集合外的复核时间仍记为评估范围缺口。命令 DAG、全部拓扑排序、跨侧 Replace 已在生成器 `command_schedules`/`action_drafts` 中；完整合法动作覆盖与候选外 Q 上界（第 4 项）仍为 Unknown。
- **2026-11-17 同核路径风险接线（#107 第 5 项的一部分）**：`PathRiskContract.isolated_margin` 携带交易所逐仓保证金律（leverageBracket 档位、tick 价格原子、名义乘数，安装/构建时与合约逐项核对，账户须为 ISOLATED）。无跳跃段上保证金缓冲 = 观测初值 + 同一 mark 管道上的权益变化 − 维持保证金变化（档位在区间端点与档界处取精确范围），整段管道 ≤0 锁存 Margin 越界，可能越界记 Unknown。路径风险初值来自真实账户（`account_path_risk`：mark 处交易财富、核对过的持仓、逐仓缓冲；持有期/敞口历史为 Unknown），`release-plan --core-wal` 与 rooted 初始化都用它。rooted window 的新增风险动作还须其后被求解策略到达的每个正质量分支没有越界和未知锁存。仍未闭合：跳跃（成交）后的逐仓保证金转移、全仓保证金、强平/ADL 与 T 后延迟/失联/失败/未通知成交分支（`joint_adl_and_exit_branches`）。
- 当前普通新增风险仍被真实资格检查拒绝。ModelUnavailable 是对缺失证据的正确处置，不能被计作“整个生产系统已完成”。
- 同一 alpha family 已加入有限存储表示的可选守恒区间界，并接入 Full/Restricted/Gated 与固定 g；该界不替代连续过程总误差。七 θ 浮点重建反例已由显式完整 ThetaMeasure 和精确二进制乘积和比较修复；连续问题总误差仍待完成。删除无调用旧 CTMC 后端及零引用 Dependencies，保留实际动作域。详见 [有限界与退役核验](evidence/2026-11-16-finite-alpha-bounds.md)。

- 真实来源训练升级 dataset v3：原始包、source/clock/coverage、当包观测掩码与有来源的初始快照；先验时间不可静默平移。长期报告从原 Core WAL 重算并核对归档截止和全内容 SHA，零预测样本不报告已验证。详见 [来源与学习核验](evidence/2026-11-16-source-learning-checks.md)。这修复证据真实性，不等于真实未来经济资格。


- 本轮联合表示迁移：完整 θ 质量、逐命令 DAG/隐藏生效、实际激活优先级、独立订单/命令价格与路径资源。删除 θ×双侧生效位、共享阶梯定价假设和本地 prepare/send 指数等待；本地执行事实由 Core 状态驱动。来源掩码与确定性已知时钟分开，静默/私有通知不凭空观察新行情。详见 [本轮集成记录](evidence/2026-11-16-command-path-integration.md)。该批仍在集成，不能把源码存在视为全部验收。
- 本轮继续接入改单因果终态：`ReceiptOutcome` 显式区分 Accepted、Rejected、AmendCancelled；取消确认保留旧订单 generation/价格，缺失逐笔成交继续作为债务等待核实；Connector 学习证据按原命令回执身份和原接收时间归档。当时 State schema 升至 25、Action evidence 升至 v3；相关固定输入检查属于历史记录。本次迁移见第 3 节，不沿用历史 all-targets 通过结论。
- 最新只读差距审计再次确认：有限 alpha chart 不等于一般连续时间/价格/资源域 evaluator；Catalog 仍不证明全部合法整组价量/档位/管理动作覆盖；路径风险当前仅在特定可证明连续段给出 enclosure；真实自有订单的动作条件未来经济统计不足以资格普通新增风险。对应候选外 scope gap、joint_path_risk、joint_statistical_scope 保持 Unknown，禁止新增风险是正确拒绝行为而非完成证据。生产 `Catalog.gaps`、`SideState.gap_ticks`、`Price.behind_slot`、FeeGate/GateTable 已删除，独立订单价格及 QVI 经济判断保留。历史测试仍有旧构造器，按用户要求本轮不修改或运行测试，不能宣称全仓库旧引用已经清零。
- 旧 Dense observed 拟合不能给 Joint Program 打分或铸造 `market:observed_program` 资格；移除零调用的 Session 测试安装旁路，所有配置安装走同一 admit。

### 2026-11-17 本次实现

详细代码范围、核验及未闭合条件见 [本次实现记录](evidence/2026-11-17-first-arrival-and-legacy-cleanup.md)。

- 策略复核期限与内部正性网格分离；同核静默质量逐步传播，观察路径在首次数值到达停止，并携带实际到达时间。仍缺连续到达积分和分裂误差证书。
- 联合表达式与 Reset 使用向外舍入区间；不以浮点端点值代替整域字段界。字段包围不等于连续转移、观察分区或完整价值证书。
- Alpha 同一 DAG 递推已接入输入的逐源局部残差和终端误差；缺一项则 Unknown。这是有前提的 family optimum 界，不是浮点选中策略的可执行下界。
- 确定性仿射漂移段采用 Picard 包含验证，端点物理区间跨段保存；实际 Reset 搬运区间与跳跃财富，扩散、无证明的映射与一般首次越界仍不获资格。
- 新增从 Core 快照推导被动整数动作域的接口及容量检查；当前尚未接入生产决策，Reduce/跨槽依赖/连续复核与候选外证书仍缺失。
- 真实动作证据导出保留已提交 Core 状态中的决策前联合 predictor；它是当时活动 flow 的先验，不是选中动作的完整分量预测或未来收益证明。
- 生产 FeeGate/GateTable、固定档距字段及 `release-plan --gate` 删除；当前手续费新鲜度、严格被动报价和执行安全门保留。

## 2. 当前代码能力与剩余验收

| 模块 | 当前实现 | 尚需证据或实现 |
|---|---|---|
| 产品边界 | 两个 crate：mm-core、exchange-connectors；Shadow/Real；独立 watchdog、离线工具与只读状态 | 完整最新 Linux 运行验收，辅助命令不是第三策略模式 |
| 因果观察 | Session 即时提交 EvidenceApplied；删除 Held/Frozen 等经济等待队列；真实事实与 joint posterior 同 WAL 事务 | 任意连续观测和一般缺失历史的受认证过滤域 |
| 联合模型 | JointPosterior 保留隐藏物理库存/订单/通知、θ 记忆；public/private/no-message/reconciliation 同 K | 通知、队列、动作影响、参数支持的真实统计识别与统一误差 |
| 财富 | 同路径 Fill/费用/官方 Mark 增量；连续原子用物理分支库存；编译和安装核对货币单位 | 全路径首次越界、强平/ADL、极端跳跃与失联结局 |
| QVI | 同 K 未归一化观察算子；不可变 guarded alpha family；固定物理 chart 内任意后验质量及零支持面求值；V/Ŵ/Û 共享域，未来节点重查合法性；固定 T 后同 g；有限存储表示在精确守恒及整域 guard 条件下有可选区间界 | 任意连续 t/X/r 求值与误差、真实连续观察密度、完整动作域及候选外差；上游算子构造和真实过程总误差尚未证明 |
| 固定 T/g | 删除滚动经济时钟；同 K 固定 g 有限处置图；有限平稳闭合 tail 保留正 survival；授权 g 身份核对 | 一般多分支/pending/连续状态退出；真实可执行处置及失败分支统计界 |
| 减险 IOC | 显式 law 支持部分/全部/拒绝 outcome、更优成交价、Fill 同批终态及早到终态；缺失逐笔成交形成待核账 claim，不预记财富 | 并发 IOC、一般多新 Fill 报文、缺口重发律、真实参数资格及目标账户执行证据 |
| 恢复/替换 | retained 统计与实际账务分别保存；显式 reactivate/refilter/原子替换；风险资源不重置；正的终态查询与首次私有通知分离，查询绑定真实持久尝试时刻 | 任意缺失历史/表示改变可迁移的证书；目标机断电/UNKNOWN 实测 |
| 动态事实 | 官方规则/费用/账户/逐仓配置/限额等带来源和失效；未知保持未知 | 获授权账户的持续实际核验，不能由 fixture 推断 |
| 长期学习 | 冻结决策预测、生命周期、真实 Fill/费用/成熟 mark、独立持久学习记录 | 真实自身样本及 action-conditioned 未来经济合同；诊断 summary 不授予风险 |
| 执行/保护 | WAL durable-before-send、UNKNOWN、fencing、dead-man、普通/适用 Algo 撤单及核账 | 最新目标 Linux 及获授权账户的真实全链路保护/恢复 |
| 发布 | 不可变 Linux manifest、完整文件/ELF 身份、配置/账户/市场/退出授权绑定、原子安装/回滚 | 对应架构/ABI 的实际构建和服务器验证；源码 shell 检查不等于部署 |

risk_actions_qualified 不再把样本 hash、样本数、50–50 评分或历史已实现损失当成未来统一保证。普通风险动作没有实质 future-economics verifier 时不获资格。joint_continuous_domain/joint_statistical_scope/joint_path_risk 反映实际缺少的能力；不能删标签或硬编码 true。

## 3. Schema 与兼容性

当前工作树为 **State schema 27 / Release schema 11 / Joint law schema 4 / builder v13 / Action evidence v5**。State27 新增持久物理坐标区间及不确定性状态；旧 FeeGate/档距字段删除并严格拒绝。Action evidence v4 必填决策前 predictor 字段，显式 null 表示不可用，不能把缺失字段当旧版兼容。保留原 WAL/资金证据；没有重写旧证据或提供永久兼容壳。

本轮没有迁移测试及 checkpoint fixture，也没有运行测试/CI。历史测试中仍有已删除字段的构造器；当前不声称 `--all-targets` 编译通过。

State22 曾引入 Intent.attempted_ns、confirmed_completions 和 pending.queried；Reconciliation 支持终态，State25 fixture 由校验旧 fixture 内容后经正式 Rust State decode/encode/digest 生成；旧 fixture 不再有运行时代码兼容。固定历史状态缺 attempt 时间则显式 null，查询不能凭创建时间放行。

时间合同新增必填 `Artifact/Program.time_origin_ns`，以整数差投影模型时间，最大 offset `2^52 ns`；绝对授权 `expires_ns` 保持整数。`Delivered.received_ns` 保留真实观察时刻；恢复/重过滤保持原安装谱系的固定原点。训练 dataset v3 和生成/拟合输入必须提供同一原点，不能从已经失去纳秒精度的旧绝对浮点秒恢复。该上限属于显式数值支持域，超出拒绝，不能滚动原点延长 T。

Joint 与 Dense 是不同的 ValueRepresentation；生产 Release 要求 Joint。clock 滚动映射已从当前 runtime 删除。新的 alpha family 安装核验重新生成实际边/合法动作/终端；数据字段私有且仅提供只读访问，反序列化后必须再验。固定物理 chart 内后验质量变化不重新编译整个 T；一般连续 t/X/r 变化仍未覆盖，不能据此宣称完整在线连续域。

## 4. 已执行检查与不能外推的范围

本页只收录总控/owner 实际回报；最终统一记录仍须补最终 SHA 与完整命令：

- 本批 alpha/State23 检查与剩余范围见 [联合信念求值记录](evidence/2026-11-16-alpha-family-checks.md)。先前提交的检查记录如下，不能自动算作新源码全部已验证。

- State22 查询恢复检查见 [查询与持久时钟](evidence/2026-11-16-query-recovery-checks.md)：联合通知29/29、Core46/46、runtime17/17、Session8/8、查询时钟2/2、学习7/7、safe_exit12/12、全目标离线编译通过。无真实订单授权或完整模型资格。

- State21/早到终态/保守舍入/完整候选的本轮检查见 [终态与数值核验](evidence/2026-11-16-terminal-numerics-checks.md)：Core 45/45、联合通知26/26、稳定性3/3、Hawkes5/5、稀疏Bellman9/9、runtime17/17、候选2/2、safe_exit12/12、Session7/7、学习报告7/7、校准4/4；最终 all-targets check、fmt 和 diff check 通过。下面是前一提交的历史检查，不能替代本轮记录。

- 固定时间原点迁移后的最终定向检查：联合通知 23/23、runtime 17/17、状态安全 4/4、Core 学习 14/14、财富 21/21、Session 恢复 7/7、学习报告 7/7、safe_exit 12/12 均通过。旧浮点时间兼容检查已删除，财富组数量由23变为21；新的 epoch/整数 duration/截止检查在联合通知与 runtime 组覆盖。稀疏 Bellman 8/8 此前通过，其源码随后未再改动。
- **历史提交** whole-tree `cargo check --workspace --all-targets --features offline-tools --locked --offline` 已通过；本机为 Darwin arm64 / rustc 1.99.1。精确命令和适用边界见 [本轮检查记录](evidence/2026-11-16-implementation-checks.md)。这不是目标 Linux 运行证据。
- 保护/执行安全定向检查 44 项、授权 18 项、发布清单 12 项、mandate schema 2 项、配置生成固定输入 25 项已有通过记录；没有运行 CI 或交易仿真。
- 最新目标机 `ubuntu@13.114.88.41` 已成功只读访问。当前运行旧代码 `7a101e15…`，没有 ModelRelease，实际状态包含 `public_ingress_overload` 和 `reconciliation_required`，不能计作完整 QVI Shadow。身份、资源和样本计数见 [目标机审计](evidence/2026-11-16-target-audit.md)。
- 目标实例 2 vCPU/约 1.86 GiB RAM/无 swap。`a5b1686…`（State23/Release10）的两份不可变 Linux 二进制已构建并通过目标机 manifest、ABI 和 `--help` 加载；详见 [Linux 记录](evidence/2026-11-16-linux-release-check.md)。未切换服务；这不覆盖后续连续演化改动，也不是完整 QVI Shadow。现有检查点 State15，不能直接用新 schema 恢复。
- 未运行 CI、策略模拟器、数值 Oracle、真实下单或未经批准的故障注入。数学推导、有限输入检查、真实统计和账户经济表现分别验收。

## 5. 下一步关闭条件

1. 连续过滤/价值 evaluator、法定动作边界、时间/状态域和局部到全局误差形成可重算证书。
2. 统一 K 下的路径风险及一般处置失败/延迟/通知结局建模，连接真实执行 g 和独立授权身份。
3. 冻结按时间顺序的真实预测/自身订单证据；识别完整动作条件未来 law，证明支持内置信范围及支持外差。
4. 最终生产源码/schema 串行检查后提交；历史测试/fixture 的迁移未在本轮执行；用精确 Rust 工具链在匹配架构/ABI 的 Linux 构建不可变 release。
5. 在已确认目标机验证最新无发送 Shadow、P99.9/峰值资源、WAL/恢复/保护。Real 账户、交易对、资金/损失/动作和 T/g 必须另外明确批准。

## 6. 历史目标机记录：仅限 2026-11-15

以下来自既有记录，保留以便复现；没有在本轮重新验证，不能用于新 joint 模型或当前部署资格。

- 东京 Lightsail：2 核 / 1.9 GB。历史 mm-install.sh --no-build 与 preflight 记录 chrony 偏移 2 µs、WAL 19,034 records/s、commit p99 10.4 ms。
- binance-SOLUSDC 为无 ModelRelease 的 public Shadow；报告 ModelUnavailable: no ModelRelease configured、failures: 0、clean_shutdown: true，没有 QVI Proposal。
- 当时修复公开快照判定和 RepairTorn 恢复路径；公开流 5 分钟内单连接、无重连，启动曾有 snapshot bridge missing。
- latency_session_apply p50 0.13 ms、p99 4.2 ms；这是没有模型时的局部处理延迟，**不是 Receive→Proposal P99.9**。
- 历史存储约 10 GB/天，上限配置约 36 GB；不代表当前长期学习/完整模型的磁盘或资源需求。

## 2026-11-17 后续代码集成（尚未完整验收）

- Alpha 点求值保留公共观察策略 trace，条件区间分别包围实际选中策略及 family optimum；动作优势的减法和误差均向外舍入。局部残差、终端误差或整域合法性缺失仍为 Unknown，不代表一般连续 t/X/b/r 完成。
- 过滤与控制使用相同的发布传播网格，网格不依赖隐藏支持；正性不满足则拒绝。确定性 Picard 路径允许已验证局部 Lipschitz 的非线性表达式。缺少账户保证金演化合同的正时间段不再沿用初始保证金安全界。
- 既有动作模板扩展命令拓扑顺序、ACK 依赖组合、换侧 Cancel→Post 和已识别 ReduceScope；容量超限明确失败。完整连续动作域、多波动作和候选外绝对 Q 界仍未完成。
- 选中动作预测从真实已提交状态冻结，离线按同核展开下一观察/复核分支；Action evidence v5 校验模型与命令身份。这不是整个成熟期 Fill/删失或普通新增风险的统计资格。
- Query 输出带请求身份、接收时间、耗时和响应哈希；单次响应不冒充原子账户快照、有效期或交易许可。
- 生产检查：`cargo check --workspace --features offline-tools --locked --offline` 及 `git diff --check`。没有修改或运行测试/CI；历史测试旧接口未迁移。
- 一并保存此前本地已有的 Kani/TLA 文件及配置，未运行验证，不构成形式化证明或生产验收证据。
- 最新完整 Linux Decision Shadow、P99.9、峰值内存、恢复保护与目标账户私有证据仍 NotVerified；相关 Issue 不关闭。

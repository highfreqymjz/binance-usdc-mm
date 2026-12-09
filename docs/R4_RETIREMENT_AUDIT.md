# R4 退役与验收映射审计（A7，#411/#408）

基线 `origin/main` = `e9623617`（2026-12-09 UTC）。只读审计；实际删除由文件所有者执行，本文件不是删除证据，也不是验收 PASS。方法：全库 `grep`（`crates/`、`deploy/`、`docs/`；仓库无 `scripts/`）加关键调用点阅读。未运行测试。所有者缩写：A0 engine/release/pipeline/snapshot/daemon/session 等共享文件；A1 kernel*/condition；A2 value/inventory/publication；A3 select/decide/reference/interval/orders 与 connectors control/execution/broker；A5 reward/mark_risk/terminal/risk/ledger/fees/official_mark；A6 公共 joint/*、market、model、public_learner*；A6 私有 execution/forecast、learner*、learning/observation；A4 运维与本文件。

## 1. #411 退役清单

### 1.1 已无代码残留（仅设计文档作为“已取消”提及，保留）
| 旧项 | 证据 | 结论 |
|---|---|---|
| 旧事件树/局部路径树/全路径价格树 | `EventTree|PathTree|price_tree|path_tree` 零命中；`joint_fill` 旧事件树已于 `d70c25b1` 删除 | 完成 |
| 固定 H/自然周期、再生 SMDP/Volterra/Chebyshev/长期首次穿越 | `fixed_horizon|natural_period|Volterra|Chebyshev|first_passage|regenerat` 零命中 | 完成（`Horizon*` 命中均为 Funding 覆盖区间或授权终点，见 1.3） |
| AffineOperator、稠密 P^n | `Affine|matrix_power|DenseMatrix` 代码零命中 | 完成 |
| 强制后向 Euler/ILU/BiCGSTAB | 代码零命中（`ILU` 仅 `clock_check` 的 `FAILURES` 子串） | 完成 |
| 独立 U/GLFT/平均奖励备用 | `GLFT|average_reward` 零命中；`absorb` 命中为处置终端 −L_C G=b_C（§5.2 允许）与 forecast 吸收零行 | 完成 |
| 全局 inf_θ/区间认证/零宽门 | `inf_theta|infimum|zero_width|global_interval` 零命中 | 完成；`Interval` 仅为数值外包（见 1.3） |
| 先取最大 A 再全拒 | `decide.rs:318,412` 与 `select.rs` 均按 `bound()=A−ε` 取最大且 `>0` | 完成 |
| Lead-Lag/跨市场公允价 | `LeadLag|lead_lag|cross_market|fair_value` 零命中；`learner.rs:4520` 的 `lead_band` 是 Funding 预测提前量分带，非 Lead-Lag | 完成 |
| Special Funding 前瞻 | 前瞻分支已删；`terminal.rs:333` `TerminalFundingKind::Special` 与 `binance_history.rs:133` 仅处理已入账/历史 Special 现金 | 保留（规范要求保留历史真实现金） |
| 独立 Learner/Shadow 服务 | 无对应子命令/二进制/systemd 单元；学习在 Trader 进程内（`host.rs`），`deploy/README.md:15` 已写明 | 完成 |
| 回测/模拟成交 | `backtest|simulat` 零命中；`engine_rig.rs` 为仅测试的确定性会话夹具（不撮合、不发单） | 完成 |
| RL/强制探索 | `explor|epsilon_greedy|reinforcement` 零命中；`probe` 命中为 watchdog/连接探测 | 完成 |

### 1.2 仍需处理（旧符号/入口 → 应接管的新消费者 → 所有者）
| # | 旧符号/入口 | 问题 | 接管/处理 | 所有者 |
|---|---|---|---|---|
| R1 | `kernel/generator.rs` `Representatives`/“representative” 命名（44 处），`publication.rs`（56）、`release.rs`（4） | 算法已是 §4.2 暴露/到达流量加权积分点（`build_rows`、`leaf_row` 按 ω_z/W 累加；测试 `reached_leaves_weight_points_by_arrival_flux`），但类型名与注释仍是“代表点”，易与已退役“代表中心构行”混淆 | 改名为条件叶/分区（如 `ConditionLeaves` 的发布形态），注释改述 §4.2；`residual_row` 单点调用为 §4.2 第 3 步逐点残差诊断，保留 | A1（generator）→ A2（publication）、A0（release）随接口改 |
| R2 | `joint/response.rs:36` 注释称决策路径读 `horizon_row` | `horizon_row` 已不存在；`ResponseOperator`/`maximum_seconds` 仅被 `public_learner/official_mark.rs` 的前瞻评分使用 | 删陈旧注释；确认 `maximum_seconds` 响应期来源（§3 仅允许 m(s) 作诊断/共享校准，不得成为固定 H） | A6 公共 |
| R3 | `ExecutionLaw.price_residual`（`control/model.rs:915`）及 Learner 的 δ 块 | IMPLEMENTATION_STATUS 记为“仅诊断、无生产消费者”；仅进 `same_economic_law`/`validate` 与发布触发 | §3 要求经支持保持的指数倾斜进入同一联合标记律；在此之前属无消费者字段，按规则要么实现倾斜消费者，要么删除 | A6 私有（learner、execution）+ A1（联合标记读取） |
| R4 | `select.rs:1398` `RESOLUTION = 1e-9`（成交预测数值分辨率） | 固定数值常数，未注明来源；§8 禁止人工固定容差作门 | 用 forecast 实际舍入/尾界导出，或注明为预测标签的数值精度且不进入任何决策门 | A3 |
| R5 | `kernel/joint_fill.rs:109` `MAX_COMMAND_DEPENDENCIES = 3` | 固定上限，未注明交易所/授权来源；若截断在途依赖会丢失正概率责任 | 由 Core 实际在途命令语义导出（每侧一单 + Cancel/Amend 代际）并在超限时报 Unknown，而非截断 | A1 |
| R6 | `public_learner/official_mark.rs:651-653` `MAX_ATTRIBUTION_RECORDS=4096`、`MAX_ALIGNED_MARKS_PER_CLASS=32`、`MAX_TRACKED_QUANTITIES_PER_CLASS=32` | 固定分桶/容量常数，未列来源 | 改为资源预算（§7）或证据决定，或在 PR 中逐项列来源 | A6 公共 |
| R7 | `joint/online.rs:288` `MARK_PRIOR_CONCENTRATION = 1.0` | 先验伪观测数需“明确先验或有依据父叶”（§3） | 注明依据（拟合标记律作为一次伪观测的统计含义）或由边际似然选择 | A6 公共 |
| R8 | `learner/queue_entry.rs:121` `RETAINED_COPY_FACTOR = 3`；`learner.rs:38` `MAX_CONTROL_BYTES = 1<<20` | 资源常数未关联实测预算 | 由 resource_pressure 实测余量推导或注明工程上限及消费者 | A6 私有 |
| R9 | `resource_pressure.rs:298` `calibration_index_budget`：余量 /128、步长 64 KiB | 固定份额，未按 §7 d_mem=floor(B/b_state) | 需 engine 暴露每索引状态字节；在此之前保留并列为 A4 缺口 | A4（需 A0 接口） |
| R10 | 代码注释引用旧规范章节：`engine.rs`(29)、`control/model.rs`(16)、`learner/private_calibration.rs`(16)、`learner.rs`(14)、`control/execution.rs`(11)、`select.rs`(7，含 `LiveStatus` “R3 §11”)、`joint_fill.rs`(6)、`risk.rs`(5)、`daemon.rs`(5)、`session.rs`(4)、`official_mark.rs`(4)、`public_learner.rs`(4)、`market_events.rs`(3)、`reward.rs`(2)、`inventory.rs`(2)、`decide.rs`(2)、`generator.rs`(2)、`input.rs`(2)、`exit_value.rs`(2)、`response.rs`(2) | “R3 §x”“§16.3”“§17”“K0/K5/K7”等指向已被 R4 取代的章节 | 改指当前 FINAL_SYSTEM_DESIGN §0–§8 / SYSTEM_INVARIANTS / IMPLEMENTATION_STATUS | 各文件所有者 |
| R13 | `risk.rs:119-137` 旧乘子对偶控制器：`operating_stress`、`{risk,request,capital}_multiplier_step/cap`、`maximum_multiplier_step`、`initial_risk_multiplier`、`review_seconds` 及其在 `host.rs`、`status.rs`、`operating_report.rs` 的读者 | §2 的 ν 只能来自真实约束/所有者授权，不能由自行设定步长和上限的在线乘子更新得出 | A5 用一个 PR 删除控制器和全部读者，包括 A4 文件里的读者，A4 之后 rebase | A5 |
| R14 | 任何把 Vec 概率分布放进 `Order`/`State`/`ModelState` 的做法（含为此重写 Copy/Eq/Ord 状态键），以及任何全局 POMDP 求解器或把完整概率分布离散成键的做法 | 维护者 2026-12-09 QueueBelief/PhaseBelief 决定：采用方案 (a)，信念是 Trader 由可观察历史维护的条件分布，不是隐藏真实状态；物理坐标保留 `Order.ahead: u64`、`ModelState.phase`。当前 main 没有发现这类实现，以后作为审查禁止项 | 由 A0 的 `StageCut` 用真实 QueueBelief/PhaseBelief 构造带权 ModelState 联合支持，所有候选共用；A1/A6 共用同一 FIFO/撤单/相位原语；有影响的信念用最小可观察策略记忆 | A0、A1、A6；A7 审查 |
| R11 | `deploy/bin/mm-report.py` 未汇总 `operating_window` | 报告缺 §6.3 空档分类与正机会率 | 已在 PR #708 增加 `operating_quotes` | A4（完成于 #708） |
| R12 | 测试缺口导致的无消费者测试夹具 | 第 2 节逐条列出 | 见第 2 节 | 各所有者 |

A4 自有文件本 PR 已直接处理：`background.rs`、`host.rs`、`model_lifecycle.rs`、`operating_metrics.rs`、`operating_report.rs`、`runlog.rs`、`auto_recovery.rs`、`reconcile.rs` 的旧章节引用改指当前规范；PR #708 删除 Trader 线程 7 处同步 stderr 日志并为 `Decision.live_status`（此前 select 外无读者）接上消费者。

### 1.3 核对后保留（有当前消费者或规范明确保留）
- `control/interval.rs` `Interval`：生成元奖励与动作差的数值外包，`B=A−ε_num` 的 ε 来源；不是统计区间认证。`NEGLIGIBLE_SURVIVAL_HAZARD=810` 为 binary64 下溢界（e^−810 < 最小次正规数），属数值精度常数。
- `decide::least_over_support`：未入账成交使库存只知支撑时取各支撑点最小 B——权威不确定性区间（规范 §7 保留），不是全局 inf_θ。
- `snapshot.rs` `HorizonFunding*`：普通 Funding 对 (T,T_g] 的覆盖证据；`mm-release-manifest.py:202` 的 `horizon` 为授权终点 `expires_ns`。
- `engine.rs` `DecisionCertificate`：durable Attempt/发送前复验协议身份，不是经济认证。
- `engine.rs:1576` `MAXIMUM_REDUCE_REFUSALS=3`：保护路径，属保护授权（不改，所有者确认来源）。

## 2. #408 第一阶段与 §8 必验反例 → 测试/缺口
“现有”指当前 main 上的测试函数（未运行）；“缺口”指无对应测试或生产消费者。

| §8 / 阶段一条目 | 现有测试 | 缺口与所有者 |
|---|---|---|
| 生产条件预测与价值消费者完整接通 | `condition_exposure_attributes_each_event_to_the_stay_it_ends`、`leaf_multipliers_follow_the_marginal_likelihood_strength` 等局部 | `engine::release_from_facts` 与 `stage→V→Desired` 无端到端测试（A0）；约化“验证后才启用”无实现（Schur 未接入，A2） |
| 中心化增量均匀化：短/长时、快慢混合、非对称、周期、L=0、多闭合类、M1/M2 两尾式及选择、巨大 Poisson 均值、插值与日历边界、误差累计、预算未完成时的正 B | 无（`value.rs` 局部旧测试已随接口删除） | 全部缺（A2）；预算未完成时正 B 读数需 A3 配合 |
| 21 状态游走聚合 7 叶保留 12 条有向跨叶边 | 无（`reached_leaves_weight_points_by_arrival_flux` 只验到达流量加权） | 缺（A1） |
| 队列混合 A=0/20、Poisson(5) 首 lot ≈ .4966 非 .0137 | `a_mixed_queue_belief_is_not_read_at_its_mean`（断言 .4966/.0137） | — |
| 维护者信念决定（2026-12-09）：完整队列信念首 lot 成交约 49.66%，平均前方量方法约 1.37% | `a_mixed_queue_belief_is_not_read_at_its_mean`（kernel 侧，断言 .4966/.0137） | Core 过滤器在真实 cut 上按同一 FIFO 原语更新分布、再进入 StageCut 的同一反例缺（A6 公共、A1） |
| 维护者信念决定：相同观察、不同潜在状态执行同一策略（先条件积分再最大化） | `latent_effects_and_phases_are_not_observed`（kernel 观察不泄漏相位，部分） | 生产 π/选择在观察等价支持上给出同一动作的测试缺（A2、A3） |
| 维护者信念决定：max E[Q] 与 E[max Q] 不可交换 | 无 | 缺：对每个潜在状态分别最大化会高估价值的反例（A2、A3） |
| 维护者信念决定：无回报的物理生效不触发提前撤改或补单 | `the_reference_policy_reacts_only_to_observed_events`（部分） | Trader 决策侧端到端缺（A1、A3） |
| 维护者信念决定：新单生效深度、撤单在途成交、迟到成交报告、双侧相关性、概率质量、真实经济责任、候选共享、数值误差 | `public_events_at_the_old_price_do_not_serve_a_replacement`、`a_late_fill_reclassifies_only_its_censored_generation_after_recovery`、`one_public_event_acts_on_both_sides_with_its_joint_law`、`phases_preserve_answer_mass_and_restricted_mean`（部分） | 生效时刻条件深度入队、StageCut 候选共用初始信念、概率压缩误差折算经济误差（L1 概率误差×价值跨度/2）缺（A0、A1） |
| 命令过滤同观测信念不读隐藏阶段 | `latent_effects_and_phases_are_not_observed`、`unanswered_posterior_matches_the_matrix_exponential` | — |
| A=.0030/ε=.0040 vs A=.0020/ε=.0001 必选后者 | 无 | 缺（A3：`decide`/`optimize_live_quotes`） |
| 默认直接枚举与独立穷举核对 | 无 | 缺（A3）；剪枝未启用，相关反例暂不适用 |
| 正机会 fixture 双侧（.00375）、负机会 Wait、好队列 Keep（多 .0012）、成交后补单 | 无 | 缺（A3 评分 + A0 pipeline）；不得只测手写算术 |
| 小链 L=[−λ,λ;0,0]、g=(0,1)，fill=1−e^{−λs}；常数/真实自循环奖励；C_k tilted 导数；时间步残差 | 无（`settlement_value_solves_the_absorbing_equation_with_a_proved_tail` 是处置终端） | 缺（A2 价值；C_k 递推属 A6 私有 `forecast.rs`） |
| 同 T 不同 C 翻转；P± 联合 17/36 vs 15/36；多 lot 截断相关 | `one_public_event_acts_on_both_sides_with_its_joint_law`（同一事件双侧） | 17/36、15/36 例缺（A1） |
| 取消/修改延迟、部分成交、新旧代重叠、拒绝、未决、隐藏效应不触发新单、观察等价 π 一致 | `public_events_at_the_old_price_do_not_serve_a_replacement`、`the_reference_policy_reacts_only_to_observed_events`、`a_late_fill_reclassifies_only_its_censored_generation_after_recovery`、`phases_preserve_answer_mass_and_restricted_mean` | 反应式 vs 持有小链对照缺（A2/A1） |
| 生成元非负离对角/行和零、聚合权重和 1、缺行不补零、跨度非扩张、未找到状态不读默认 | `trade_transitions_keep_the_whole_mark_law`、`a_leaf_without_exposure_has_no_row` | 跨度非扩张与数值/聚合误差分报缺（A2） |
| D_X−D_M=Φ_H−Φ_t、费用/Funding 一次、跨 T/T_g、未结责任、同版恢复 | `disposal_policy_cancels_then_reduces_the_whole_position`、`calendar_change_after_the_cutoff_is_bounded_by_the_unsettled_mass`、`booking_changes_include_late_fees_and_exclude_duplicate_notifications`、`retained_bookings_reconcile_without_market_history`、`trader_watchdog_and_learner_recover_after_segment_removal` | D_X−D_M 恒等式缺（A5） |
| 无关未知候选不阻塞正赢家；基准缺失不造假；无私有样本时公共基律可评分；校准进入发布；多次读取不重复学习 | `cold_start_publishes_after_one_fit_and_a_refuted_law_leaves_its_poisson_reduction`（公共冷启动） | 前两项缺（A3）；“校准进入下一发布”端到端缺（A6 私有 + A0） |
| 快慢约化 1ms 例（真值 1−e^{−1}，静态恢复误差 .367879）、填充、跨 Funding | 无 | 缺且 Schur 未接入（A2） |
| 分层公私校准 δ̂=τ²/(τ²+v)·r̄ | 无，且无生产消费者（见 R3） | 缺（A6 私有） |
| 参考种子与证据驱动发布 | 无 | 缺（A2 参考/发布；A4 触发侧 `host.rs` 的 `Dependencies` 已按输入变化触发，但无 Δb+ΔL·V_old 残差排序） |
| 实质计算负载、不以 Wait/Unknown 冒充性能 | 读数见下表 | 现场 NotVerified |

### 2.1 阶段一现场测量点（#408 第 3 条）→ 读数
| 测量 | 读数（运行日志 `operating_window` / 状态 / `model_lifecycle.json`） | 状态 |
|---|---|---|
| committed cut→Diff P99（含排队） | `latency_decision_cut_to_proposal`（含工作线程排队与编码）、`latency_ingress_to_applied_decision`、`latency_decision_cut_to_send` | 有读数；目标机未测 |
| 纯计算 | `latency_decision_compute` | 同上 |
| WAL | `latency_attempt_to_durable`、`core_fsyncs` | 同上 |
| 发送/生效 | `latency_attempt_to_send`、`latency_send_to_ack`（effect 不可直接观测，ACK≠effect） | 同上 |
| 资源峰值 | `rss_window_peak_bytes`、`psi_*`、`host_cpu_steal_ticks`、`learning.background` | 同上 |
| 搜索覆盖 | `scan_prices_valued/uncovered`、`decisions_search_incomplete` | 同上 |
| 正机会可估率 | `decisions_positive_b`/`decisions`、`decisions_positive_b_proven`（PR #708） | 同上 |
| 无报价原因八类 | `{side}_r4_*_ns`（PR #708） | 同上；select 遗漏未带侧信息时只能决策级归因（A3） |
| 后台发布耗时 | `learning.background.kinds.control_solve`（墙钟/CPU）、`reference.*renewal*`、`model_lifecycle.json` `timings`（PR #708） | 同上 |
| 约化成本/误差 | 无（Schur 未接入） | 缺（A2） |
| 直接枚举成本 | 仅 `scan_quantities_valued` 与决策计算时间，无逐候选 stage/lookup 成本 | 缺（A3 需在 `LiveScan` 暴露候选数与分段计时） |
| 在簿比例、空档原因、库存损益与 BBO 风险代理对照 | `{side}_resting_ns`/`authorized_ns`、`both_resting_ns`、`paired_spread_atoms`、`unpaired_mtm_*`、`attribution_residual_18` | BBO 风险代理 R_X 对照无读数（A5 暴露 b_R 实现值后由 A4 汇总） |

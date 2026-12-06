# 独立审计｜#411 清理与 #408 实盘验收前置核对（2026-12-05/06）

审计人：Claude（独立于本轮实现者）。方法：源码调用链静态核对 + `git diff` + 既有数学函数的小例复核思路；未运行编译、测试或部署（遵守本轮"不新建 CI/回测/模拟"约束，且实现方声明未验证）。审计对象：main `95dff249` + 当前工作树未提交改动（12 文件，约 +1689/−369，审计期间实现者仍在改写；本文行号以 2026-12-05 20:13 ET 的工作树快照为准，后续漂移以符号名为准）。

因果链核对方法：数学公式（FINAL_SYSTEM_DESIGN §7/§9–12/§17）→ 实际生产函数 → 生产者 → 真实消费者 → 当前决策结果 → Order Diff → 实际可用经济状态。每项给 PASS / FAIL / NotVerified。

## 总判定

| K | 数学 | 数值 | 代码（生产路径） | 接口 | 清理 | 性能 | 恢复 | 实盘 |
|---|---|---|---|---|---|---|---|---|
| K2/K3 联合经济核 | NotVerified | NotVerified | **部分 PASS**（已接入 Live 搜索） | PASS（切面校验） | FAIL（见 F1/F2） | NotVerified | PASS（语义保留） | NotVerified |
| K5/K6 库存/日历 | NotVerified | **FAIL 风险**（F3） | PASS | PASS | FAIL（F4） | NotVerified | PASS | NotVerified |
| K7 Live 搜索/Diff | NotVerified | **FAIL**（F5/F6） | **PASS**（新联合评分已进生产） | PASS | FAIL（F7 死代码） | NotVerified | PASS | NotVerified |
| K8 执行校准/恢复 | NotVerified | NotVerified | PASS（费用/价格残差有真实消费者） | PASS | PASS | NotVerified | **PASS（语义核对）** | NotVerified |
| K9/资本 | NotVerified | — | PASS（配额停用重复影子价格） | PASS | PASS | — | PASS | NotVerified |

**#411 不能关闭；#408 全部实盘项 NotVerified（无真实环境证据，符合预期——部署前置未满足）。**

## 已确认进入生产路径的新算法（因果链证据）

Live 决策链：`Engine::decide` → [optimize_live_quotes](crates/mm-core/src/control/select.rs:1659)（engine.rs:4714 调用）→ [score_live_candidates](crates/mm-core/src/control/select.rs:6276) → `JointEconomicScorer::new`（select.rs:6431 构造）→ `Search::value`（select.rs:5585）逐数量调用 [joint.difference](crates/mm-core/src/control/select.rs:5680) → `economic_core_review_from`（select.rs:4993/5031）→ `joint_fill::economic_review_from` → `TerminalLaw::economic_difference`（joint_fill.rs）→ 赢家 `AdvantageBound{lower_bound,upper_bound}`（select.rs:7998）→ `economic_admission_matches`（select.rs:920，要求下界>0 且包含于 score）→ `Engine::apply_decision`（engine.rs:5317，切面签名+准入复验）→ `prepare`（engine.rs:4031）→ durable Attempt → session 发送（session.rs:628 `commit_decision`）。断链处：双侧 follower 候选被直接跳过（select.rs:5606/7516，无 omission 记录）；`value_legacy` 与 `LiveScan::value_inventories` 已 `#[cfg(test)]`，不再决定实盘动作。

联合核经济计价使用真实 Official Mark 原子（joint_fill.rs:808 `edge = mark - price*MARK_SCALE`），不是 BBO 中价；费用残差与成交条件价格残差经 `PathEconomics.fill_price_residual` 进入现金与终端余责（joint_fill.rs diff）。

## 发现清单

### F1【HIGH｜清理+数学】状态页声称与代码不符（已过时）
状态页 2026-12-05 K7 条目称 "`economic_core_review_from`…没有生产调用点"，但当前工作树 `JointEconomicScorer` 已在生产路径调用（select.rs:4993/5031）。同时最新 #407 条目又说 "`Search::value` 因而拒绝候选"（strict_continuation 门），但该门在最新快照中已被移除，`difference()` 不再返回认证标志（select.rs:5047 签名 `Result<(Interval, FillMoments)>`）。**影响**：验收记录不能反映实际调用链；#411 要求"每个 PR 引用实际调用链"。修复：状态页按当前代码重写；明确 strict 证书门是移除还是待接回。

### F2【HIGH｜数值】联合核把所有公开后继标为 Unidentified，正优势判定实际依赖"未知路径包络"
`economic_public_successors_from`（kernel.rs:934）对每个首达 cell 发 `SuccessorKnowledge::Unidentified`（无原生 Official Mark/FIFO/命令联合条件律）。经济差 = 已识别质量差 + 未识别路径的 `[−spread, +spread]` 包络（joint_fill.rs `economic_difference` 的 `signed_value.clamp(±spread)`）。当前没有任何已知联合事件路径，因此**任何"下界>0"的赢家其正优势完全由未识别包络的下端决定**——这不是假点律（未识别被如实保留，方向正确），但意味着当前不可能产生蓝图 §17 要求的"带符号动作差 + 严格 ε"意义上的已认证正优势。`positive_economic_advantage` 标签因此系统性依赖 F5 的认证缺失。**结论**：数学语义诚实（NotVerified 而非 FAIL），但生产闭环未成立，与状态页"0/7 可验证完成项"一致。

### F3【HIGH｜数值】`chosen_certified: chosen.is_some()` 把"经验估计"冒充"认证"（select.rs:8095）
`live_status`（select.rs:6148）以 `chosen_certified` 区分严格证书与经验 ε；新联合路径对选中赢家硬编码 `chosen_certified = true`（select.rs:8095）且赢家 `error: 0.0`（select.rs:5772）。而联合差含未识别包络（F2），其下界不是"严格证书 ε 之外的正优势"。**影响**：`positive_economic_advantage: true` 可在无严格证书时发布，直接违反 #408 "区分 `positive_economic_advantage` 与经验估计"及蓝图 §11。最小修复：`chosen_certified` 应取自行级 `all_values_certified` 与联合核"全部后继已识别"条件；或在该条件不满足时禁用该标签。`ranking_unproven` 的 `floor = winner.advantage − winner.error`（select.rs:8070）因 error=0.0 退化为 `least`，语义仍保守（更严），可接受但应在注释中说明。

### F4【MED｜清理】#411 清单残留与死代码
- 已退役✓：`queue_continuation_covering`、`largest_projection_error`、`remainder_law`、`remainder_values`、Shadow/回测/模拟成交/固定最小量均无残留。
- 残留✗：(a) `forward_error` 仍进生产数值容差与发布误差（inventory.rs:3652/3825/4379，`reference_error = forward_error + funding_cash_error`）；其来源是 M-矩阵超解+γ 舍入项（smdp.rs:960–1010），**是有依据的前向误差估计而非任意常数**，但 #411 要求"无证条件数 forward_error 作为严格界"退役——当前它在 `ReferenceSolveReport.validate` 只检查非负有限（inventory.rs:2034），未标注"估计 vs 严格界"，且被 `score_at` 当绝对值误差半径使用（inventory.rs:985）。需要明确分类标注或改为区间。(b) 行缓存剪枝被硬关（select.rs:7333 `cache_rows = false`、7395 `old = None`）但整条 transport/prune/remember 代码与 `held_history`/`previous`/`unchanged_review` 机制仍在（select.rs:7277–7510、8003+），属"被替代路径未实际删除"。(c) `QueueContinuationLaw` 在 `LiveScan` 仅有 Weak 句柄用于缓存身份比较（select.rs:5394+），无估值读取——状态页已如实记录，保留待接。
- `MarketQualification`（model.rs:56）有真实消费者（engine.rs:9978+ 发布切面核验、learner.rs:4229 安装比较），不是旧统计资格门，**不属清理对象**✓。

### F5【HIGH｜接口+恢复】`AdvantageBound` 字段改名破坏旧持久化字节（select.rs:810）
`{advantage, error}` → `{lower_bound, upper_bound}`，结构带 `#[serde(deny_unknown_fields)]` 且无 `alias`/迁移。`DecisionRecord` 内嵌于 `State.last_decision`（engine.rs:1317，checkpoint 序列化）并经 WAL `Event::Decision` 重放（engine.rs:8229、9778 `from_value`）。**旧 checkpoint/WAL 中的决策记录反序列化将失败**：全量重放或带 `last_decision` 的检查点恢复会被拒绝（检查点进 `*.rejected` 隔离）。这正是此前 `MakerFee::fee_residual_rate` 零值省略序列化（model.rs schema 40→41→42 迁移，model.rs:1497）专门规避的恢复破坏。最小修复：加 `#[serde(alias = "advantage")] #[serde(alias = "error")]` 不可行（语义不同），应升 WAL/检查点格式版本并显式退役旧决策记录（`last_decision` 置 None 重放），或保留旧字段只读兼容一个版本。#411 "旧版切换到 R3 用新实例、新 WAL"可作依据，但**同版重启恢复**必须在报告中明确为已知破坏。

### F6【MED｜代码】双侧候选静默跳过，无归因记录
`Search::value` 对 `follower.is_some()` 直接 `return Ok(None)`（select.rs:5606），`scan_posts` 同样（select.rs:7516）。价量循环仍计算双侧组合域并计入 `pair_quantities_domain`（search_incomplete 判据），但跳过原因不写 omission。#408 要求空档/未覆盖"按互斥主因记录"。当前会以 `search_incomplete` 兜底，语义尚可，但"双侧联合待接"与"预算截断"不可区分。建议加 `OmissionSubject::Candidate` 记录。

### F7【MED｜数值】冻结前瞻标签仍走旧 BBO 中价路径
赢家 `forecast_label` 由 `LiveScan::forecast_label`（select.rs:8317 调用）生成，其 `reference_ticks = BBO中价 + base_ticks`（kernel.rs:13784/13884）；而联合核现金用 Official Mark（joint_fill.rs:808）。K8 状态页已如实记录此不一致（"尚无证据把该 BBO 残差映射为 Official Mark 成交条件残差"）。**确认属实**：评分（Mark）与标签（BBO）参考系不同，前瞻校准闭环 NotVerified。`TerminalLaw::fill_price_moments`（joint_fill.rs:835）仍无生产调用者——与状态页一致✓。

### F8【LOW｜接口】ns→秒浮点转换无包络
`continuation_value` 以 `remaining_ns as f64 / 1e9`（select.rs:5117 附近）把纳秒整数转秒，未用向外舍入；节点比较在 `score_support`/`strict_difference_support` 内用浮点（inventory.rs:1001/1601）。单射且量级小（<1e6 秒，f64 精度足够），实际风险低，但与代码库其他处 `calendar_time_difference` 的统一舍入合同不一致。建议统一。

### F9【INFO】K8 恢复语义核对（PASS）
`recover_settled_fills`（private_calibration.rs:2119+）要求：终态认证累计身份集合→逐笔账本成交（`managed_order_id`/数量/lot 对齐）→冻结时钟 `fill_time_match` → `fill_generation_match`（Amend 代际只由已确认回执有效区间判定，Rejected/AmendCancelled 保留原代）→任一笔不可归属则标签保持未成熟、不记零成交。`covers_generation` 旧门已被 `fill_generation_match` 替代且保留时间/代际双检查。未见"恢复后水位重置"路径；`request_budget.rs` 的 `used` 持久化与"不退还已消费额度"（:846）保持。费用分组键含费表版本（状态页声称，diff 中 `fee_residual.schedule` 迁移检查 model.rs:1498 佐证）。

### F10【INFO】#408 实盘前置
无真实环境证据：P99、覆盖分母、净财富、补单时延、2vCPU/1.9GiB 资源全部 NotVerified——正确，因为数学/调用链前置（F2/F3/F5）未闭合，且维护者未批准部署。`live_status` 六标签结构（select.rs:6150+）与 #408 要求的分流一一对应，结构合格；但 F3 使 `positive_economic_advantage` 不可信直至修复。

## 对 #411 关闭标准的逐项回答

| 审计项 | 判定 | 依据 |
|---|---|---|
| 数学：公式与适用条件一致 | NotVerified | 联合核数学方向正确（真实 Mark、未识别如实包络），但无已识别联合后继，无法核对全部适用条件 |
| 数值：有效误差传播 | **FAIL**（F3）；其余 NotVerified | `chosen_certified` 硬编码、`error: 0.0`；`forward_error` 分类未标注（F4a） |
| 代码：新算法进生产路径 | **PASS**（K7 联合评分）；K3 公开核部分 PASS | 因果链见上；`fill_price_moments`/`economic_public_review_from` 独立入口仍无消费者 |
| 接口：时钟/单位/状态语义 | **FAIL**（F5）；F8 低风险 | AdvantageBound 持久化破坏；ns→秒无包络 |
| 清理：被替代路径实际删除 | **FAIL**（F4b/c、F1） | 行缓存机制死代码、状态页与代码不符 |
| 性能：真实耗时证据 | NotVerified | 本轮无实测；行缓存硬关意味着每 cut 全行重扫，#408 的 P99≤5ms 前置更紧 |
| 恢复：不丢订单/库存/费用/授权 | PASS（语义）；**FAIL**（F5 持久化字节） | F9 核对通过；旧决策记录不可反序列化 |
| 实盘：独立经营证据 | NotVerified | 未部署，正确 |

## 建议的最小修复顺序（不动架构）

1. F3：`chosen_certified` 接回真实证书来源（行级 `all_values_certified` + 联合核识别状态）。
2. F5：决策记录格式迁移（新 WAL/检查点版本 + 旧 `last_decision` 显式退役），或恢复路径拒绝时明确报告。
3. F1：状态页按当前代码重写调用链与 strict 门状态。
4. F4b：删除已硬关的行缓存 transport/prune/remember 死代码及 `held_history` 相关机制（保留 `preferred` 若仍有消费者）。
5. F6：双侧跳过写 omission 归因。
6. F2/F7：属实现缺口（联合条件后继生产者、Mark 一致的前瞻标签），不是清理项；按 #407/#409 既有计划继续。

审计限制：未编译、未测试、未运行任何验证命令；行号基于审计时快照，实现者仍在同树改写（审计期间 `difference()` 签名与 strict 门已变动一次）。所有"PASS"仅指源码语义核对，不构成 #408 实盘验收。
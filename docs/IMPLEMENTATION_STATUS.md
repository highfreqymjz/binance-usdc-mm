# R4 实施交接、顺序与验收（2026-12-09 UTC）

唯一数学：[FINAL_SYSTEM_DESIGN](FINAL_SYSTEM_DESIGN.md)。权威：[SYSTEM_INVARIANTS](SYSTEM_INVARIANTS.md)。合同基线 main `8f5b5c07`；当前源码 `remote-main` `780aa17a`（本页随之更新）。`cargo test --workspace --locked --no-fail-fast` 全部通过（mm-core 64、exchange-connectors 32），workspace 无编译警告。全部测试是解析/确定性 fixture，不是市场回放、模拟成交、目标机性能或盈利证据。未部署、未发单、未变更风险或部署授权。所有工作包仍为 NotVerified，直到 #408 独立验收与目标机证据。

## 当前生产调用链（`780aa17a`）
1. Learner 在模型发布时调用 `engine::local_continuation_from_facts`：合同 X/M 约束（`OperatingConstraints`）、Official Mark 风险证据、覆盖 (T, T_g] 的 Funding 证据（`HorizonFundingEvidence.disposal_cutoff_ns/disposal/after_disposal_earliest_ns`，T_g 之后的费率界取 `FundingHistory::rate_bounds`）。Learner 对下一次及其后每个窗口在 T_g 前结束的常规结算给出预测（`7a06351f`）：第 k 次以当前场所预测为先验，按同一 lead band 过去预测对其后第 k 次结算的误差做组间/组内方差收缩，支撑为这些 k 步误差的 95% split-conformal 区间（样本不足时用场所费率上下限），现金按同一证据。
2. `engine::release_from_facts`：真实 cut → `ProductionLaw::from_model`（条件链按冻结 Hawkes 参数与暴露证据完全相等时复用 `ConditionCache`，`efd85ff7`；release 与每个决策共用）（A6 条件链、相位律、触价/队列/Mark 律）→ `pipeline::cut_condition`/`stage` → `decide::exposure` 定义暴露叶 → `RowEconomics`（Maker 费用，处置段加 Taker）→ `publication::refine`：同一投影上 T_g→T 的处置终端 G（`release.rs`）、Funding 跳跃（条件均值费率，包络为费率支撑最大偏离×2，加结算窗口时序项）、中心化增量均匀化（`value.rs`）、按条带的反应式参考策略改善（`improvement_residual` 全域 ρ≥−界才接受）；跨度预算从 `money_per_lot_tick` 起，时间允许时四等分细化。上一版同模型、同 tick 的已证参考策略作为起点（`ReleasedTable.reference`）。
3. 结果为 `ReleasedTable`（叶、节点值、可估掩码、跨度/插值误差、奖励包络、约束、tick、operating_end、改善次数、参考策略），写入 `ControlSnapshot.continuation`（`ContinuationApproximation::Released`），随 WAL 持久化，SNAPSHOT_SCHEMA_VERSION 94；`validate` 核对约束与发布时间一致。
4. 实时决策 `select::optimize_live_quotes` → `decide::decide`：`reference::for_each_candidate` 流式枚举合法联合 plan（不构建双侧笛卡尔积；Keep、单侧、双侧顺序，每个 plan 先计一单位工作量，逐个 stage 后立即估值，资源耗尽时已估 plan 保留、以 `OmissionSubject::Search`/`SearchBudgetEnded` 记录并标 search_incomplete；价位为价差内、最优价及最优价后方 1..=`Domain::behind_ticks`：深度队列律在该侧有暴露的连续距离且在切面覆盖簿内（`Domain::behind_at_cut`），新单的前方量由 `pipeline::track_own_levels` 取切面簿该价位外部可见量；发布内的参考策略改进在模型状态观测上无深度簿，behind_ticks=0，只保留自身已跟踪档位的 Amend）（含请求窗口剩余额度 `ControlInputs::admitted`、方向/Amend/Cancel 权限、引擎报价合法性），每个 plan stage 后读表 Q=j+wᵀV，A=Q−Q_Keep，B=A−ε_num，取最大正 B，否则 Keep；Unknown/不可估只排除自身（`Omission`）。未入账成交使库存只知支撑时，对支撑内每个库存估值并取最小 B（`decide::least_over_support`）。→ Desired/Diff 经 `plan_from` 与估值转移一致性核对。
5. 生效先于回执时（`awaiting_receipt`），回执按当前相位全部应答率到达，相位照常老化（`market_events::commands`）。

## 已删除（#411，`d70c25b1`）
`control/search.rs`（区域搜索）、`kernel/private.rs`、`kernel/tail_bounds.rs`、`joint_fill` 旧事件树（Event/ConditionalEvent/TerminalLaw/propagate_until/经济复审）与其 Change 变体、旧 select 评分器及 PostRow/Cause/RowCommand、终端退出与 LocalReview 续行路径、`TerminalExitEvidence` 消费、旧 SMDP 后台 `need/short_of_need`、无读者字段。残差叶细分（`ConditionLeaves::split`）无生产消费者，已删除，取证见 `b77da3b0`。
之后（`e8cba057` 及本次）：`joint/response.rs` 无调用者的 FIFO/跳动/传播辅助函数与 `FifoEventSupport`，`ConfirmationLatencyLaw::answered_point`/`point_cdf`；命令律中无事件律读者的 `direct_answered`/`direct_thinning`/`direct_resolution`、`cancel_gone`（拒撤重发时间律）、`request_timeout_seconds` 及 Learner 的直接应答草图与 `resend_law`（事件律只读完整解决时钟 `answered`、结果份额与尾界，直接/查询两支均已含于 `answered`，拒撤后重发由反应策略产生）。模型 schema 45。

## 已知缺口（现状，非计划）
- 深度档位队列已实现：Learner `DepthLevelStatistics` 在相邻带时间戳深度更新之间按距最优档的距离 d 统计外部可见量净减（移除）、净增（新增）、外部手·秒与跟踪秒（最优档到过、有打印、自有量变化的价位不计；迟到打印/自有变化整窗撤回），发布为 `QueueRemovalEvidence.depth`（模型 schema 46）；`QueueRemovalLaw::depth_rates` 给 κ_d、α_d，未跟踪距离为 Unknown。模型状态 `own_level` 记录自有订单（否则在途/保留替换单）价位落后最优档时该价位外部可见量（cut 取覆盖簿，快照 schema 96，生成元特征 15 维）：按 κ_d/α_d 演化、前方按 ω 移除；被持有（有外部量或自有驻留）时触价移动/空档移开越过它的标记按条件剔除；最优档退到该价位时交接为 `touch_lots`，最优档越过自有价位时原最优档量成为自有档位；落后最优档的新挂单以在途演化后的该档位为起始前方量。成交联合标记：对齐器（`TradeImpacts::settle`）把成交与同毫秒 BBO 变化作为一个节点（此前同毫秒有报价即跳过，触价移动的成交全部未对齐、该质量既不在移动律也不在成交标记中），同一主动方同毫秒多笔按撮合顺序由近及远分解（每笔事前最优价为其自身价格，非末笔把静止侧最优价移到下一笔价格，末笔承担其余变化）；双方主动或缺数量/类别的节点不可识别，生产在同通道同区间以已识别打印的联合标记律代替（声明近似：可识别性与标记独立），无界尾部遍历观察到的对齐总量并按其质量归一，无任何已识别打印时 Unknown；不可识别份额未进入单独报告。扫入被跟踪自有档位的打印、最优档未跟踪（簿无覆盖）时仍为 Unknown；获批的真实生命周期条件服务分布未实现，未覆盖条件域保留 Unknown。
- 基差律与触价移动律未按条件叶细分；相位数前瞻选择未实现。
- 发布在 Learner 线程同步执行（不在 Trader 热路径）；决策热路径的 P99、资源与覆盖均未在目标机实测。
- 反馈闭环已接线：自有标签成熟 → `ExecutionLaw`（命令律、队列移除 ω、费用残差、处置/触价深度、回报延迟）→ 候选模型 → 新 release → 下一决策读取；无端到端集成测试。
- 条件叶：release 做 §4 残差细化（`a38421ee`）——每叶每通道按暴露加权中位数提出观测分位切分，以同一比较点（本 cut 的决策）求解，保留动作差变化超出双方数值误差且单位计算量最大的切分，无变化即不切；分区 `ConditionPartition` 随 `ReleasedTable` 发布（schema 95），决策在同一分区上建链。叶校准 c_ie=(β_e+N_ie)/(β_e+B_ie)（`780aa17a`）：暴露点记录结束停留的各通道事件数，β_e 取各叶 Gamma–Poisson 边际似然最大点，基础律（β→∞）不劣于它（超出舍入）或不足两叶或计数未记录时 c=1。细化循环为 `decide::refine_condition_partition`（release 以墙钟计每次求解成本、在截止预算内运行），由 `residual_refinement_keeps_splits_that_move_the_action_differences` 测试（接受移动动作差的切分直至无可切、动作差未超误差保留粗分区、剩余时间不足三次求解或 Unknown 求解保留粗分区、无截止不细化）；整条 release_from_facts 仍无端到端测试；Learner 事件归属（`add_stay`/`count_same_instant`）由 `condition_exposure_attributes_each_event_to_the_stay_it_ends` 测试，`record` 的资格条件（同参数、同模型、覆盖、无间断）未单测；同刻事件归入该刻结束的停留（声明近似）。
- 私有校准现状：队列移除 ω（含自身前瞻误差学习的 η）、命令结果/应答时钟、回报延迟、费用残差、成交条件价格残差 δ 均已发布并被模型消费。费用残差此前虽发布但无消费者（`MakerFee::with_fee_residual_law` 无调用者），现由 `release_from_facts` 的 Maker 费率（普通与处置经济）在同一官方费率表下施加；不同费率表下测得的残差不施加。成交预测不在决策路径：Trader 决策不再 stage 预测（此前选出正 B 后同步重建条件链并多次中心化均匀化，资源错误可使已有经济资格的订单被整体改为 Unknown）；Learner 在 WAL 回放中以决策所读切面（`decision_cut`，模型与发布哈希须与决策一致）调用 `State::decision_fill_forecasts`，工作量为发布求解上限与复核跨度一半，失败只记 without_point_forecast。该函数对所选计划（无正 B 时为 Keep）重新 stage，`forecast::step_forecast` 在同一联合律下（生产律与基础律：ω=1、δ=0）冻结每个在场订单至首个成交打印/触价移动的 P(F>0)、E[F]、E[F²]、E[F·(M_end−M_cut)]（终点为复核时刻，跨步漂移由同一链累积），`PrivateCalibration::decision` 据此开标签，成熟后更新 δ 与前瞻误差。δ 以 `ExecutionLaw.price_residual`（按侧 ticks/成交 lot、块数）发布，`ProductionLaw::trades` 对填单事件按成交 lot 分组做指数倾斜：各组质量不变（成交概率与 E[F] 仍为队列律），θ 使 lot 加权条件中价变化移动 δ；支撑不可达为 Unknown。两个在场订单由同一链联合求解（P(双侧成交)、E[F_bF_a]）；另一侧为保留订单时开双侧标签（`other`，Fréchet 检查计入 two_sided_unrealizable），双侧均有命令时分开开标签。零成交标签经 observe() 在触价移动处、由干净核账覆盖成交历史而成熟并计分；有成交标签（打印结束步、私有成交按原生成交 id 归属、终点取复核前最后 ticker 中价）成熟并为该侧 δ 增加一个块。原以记录内冻结预测驱动的三个标签测试随字段删除（#411），无替代测试。缺口：引擎真实回放（订单接受→成交→终态结算）无测试夹具；δ 的倾斜按单事件条件矩施加，冻结预测中的跨步漂移变化由校正/基础前瞻得分度量而非假设为零。旧 `Evaluated.command_fill_forecast` 与 `control::fill::FillMoments` 已删除（#411）。
- §8 私有残差对同一联合标记律的指数倾斜（队列实际服务 K 的删失似然、条件 X 响应）未实现；Serve 量仍取对齐公共成交的普通量经 FIFO 分配（公共结构估计）。§12 折扣统计 η 的成熟 log score 一维优化仅公共 Hawkes 有（`joint/online.rs`），私有块未实现。
- 无目标机、真实私有数据或生产延迟证据；未验证任何经营结果。

| 顺序 | Issue | 状态（`780aa17a`） |
|---|---|---|
| 1 A0 | #485/#406 | NotVerified。stage（含相位后验）与唯一集成在 engine/pipeline，已被 release 与 decide 共用。 |
| 2 A5 | #410 | NotVerified。X/M 约束、处置深度律、保护性 Reduce 定价、处置策略在 T 切换、结算值 G（`844620a1`、`e44d4246`）已接入 release；Special 前瞻已删除。 |
| 2 A6 | #409 | NotVerified。条件暴露、可见最优档坐标、入队与新价位律、未回报自有成交与私有回报时钟（`fddeaf2d`、`c7d54213`）、回执时钟（`d70c25b1`）。缺口见上。 |
| 3 A1 | #407 | NotVerified。生产 `EventLaw` 经 `ProductionLaw` 建 CSR 行，被 release 消费。 |
| 4 A2 | #407 | NotVerified。唯一价值发布与带状参考改善（`cf10b4ca`、`ee18c55a`），发布即续行并持久化（`b77da3b0`），参考策略跨发布延续（`d70c25b1`）。 |
| 5 A3 | #407 | NotVerified。生产决策读发布表，直接联合枚举（`803a4820`、`b77da3b0`）；请求窗口额度与未入账库存支撑（`d70c25b1`）。 |
| 6 A6/A4 | #409 | NotVerified。条件链缓存（`efd85ff7`）、条件叶细化与校准（`a38421ee`、`780aa17a`）、多次结算 Funding 预测（`7a06351f`）；私有倾斜校准、叶校准、目标机性能未完成。 |
| 7 | #411 | NotVerified（独立核对待 A7）。删除见上。 |
| 8 A7 | #408 | NotVerified。 |

## 第一阶段：生产资格（不要求已证明盈利）
1. 通过完整 workspace check/test、release 构建；独立数学反例见最终规范 §8，包括正机会实际 Desired、Keep/撤改、真实补单、联合多 lot、风险/资金边界、无关缺失不阻塞。测试只用解析/确定性 fixture 和真实观测的前瞻预测核对，不建回测或模拟成交系统。
2. 权威协议、账务、账户、合法域、durable Attempt、围栏、Watchdog、同版恢复、旧义务/已用额度迁移及配置真实核对。不得为达到资格绕过安全。
3. 目标机实测有意义的 cut→Diff P99≤5ms（含排队）、纯计算、WAL、发送/生效、资源峰值、报价搜索覆盖、正机会可估率、沉默原因分类、后台发布耗时、约化成本/误差及直接枚举成本。缺少现场机器证据时 NotVerified；任何只读/目标机测量仍按现有权限，不能自动启动普通发单。
4. 维护者核对实际经营资本、风险/停止与保护权限、T/T_g、旧实例和待部署 SHA，明确批准后按 OPERATIONS 新实例交接。不存在先证明 Alpha 才批准收集真实数据的循环。

## 第二阶段：授权内真实经营研究
真实单/双侧在簿率（授权时间与可观测时间分母）、空档原因、库存损益与 BBO 风险代理对照、成交/撤单/补单、队列、markout、预测 T/C、费用/Funding、净财富、条件误差及新发布消费。按真实依赖与样本不确定性评估是否继续；不设固定 500/2000 笔门、固定利润或收益保证，不据缺少正样本断言市场无 edge。所有者事先批准资本、保护及停止标准；没有授权不能上线或增加风险。阶段一可 PASS 而阶段二 NotVerified；后者不能伪造，真实证据到齐才关闭 #408/总合同。现有风险、亏损锚、杠杆及已用额度保持不变。

## 记录规则
每个工作包记录：base→SHA/PR、负责文件、实际消费者、数学/协议/编译证据、已删除项、当前覆盖与阻塞、下一步。历史仅保留 Git；最终只有数学、权威不变量、当前实施与运行/部署手册，不另写旧算法或过渡方案。

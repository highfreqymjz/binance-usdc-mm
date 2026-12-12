# R4 实施交接、顺序与验收（2026-12-09 UTC）

## 累计净财富奖励矩

价值模块已有固定参考策略的双矩生成元原语。每个事件先把自己的现金变化与对应后继的矩相加，再按事件率聚合，保留真实自跳事件的现金变化。连续现金流通过一阶矩导数中的现金流率和二阶矩导数中的交叉项进入。

二阶对数估值要求独立证明全路径累计现金支撑和严格正权益。余项按 `x=C/w` 对 `t²/(1+t)` 从 0 到 x 积分的符号分别给界，使用二阶矩即可。生产处置取 Taylor 区间、全路径对数区间及同一参考策略 Jensen 上界的交集；Jensen 不提供下界。已有稀疏标记行的均匀化时间积分和联合日历跳转原语。Poisson 截断分别用生存概率和超额阶乘矩界定两个奖励矩的截断误差。物理生成元可选择保留聚合前的联合现金标记并交给均匀化。全路径支撑使用终端现金与逐边变化求闭合区间，遇到无法封闭的奖励循环返回 Unknown。生产发布先尝试处置区段的物理矩传播。精确时点 Funding 续值按日历顺序构造物理状态层，再按逆序传播现金支撑与累计矩。非零 Funding 时间窗使用同一物理路径耦合，按窗口事件概率、Funding 现金跨度与路径最低权益界定对数误差。跨越既有日历边界或缺少正权益证明时转回财富续值。该路径与财富续值共用终端处置现金定价，并要求完整覆盖、全路径正财富及对数区间满足发布预算。认证不足时发布端继续使用现有财富续值。物理事件标记保留开仓和改单后的权益门槛，按同一标记的现金变化反推全路径最低起始权益，并接入当前处置发布认证。经营截止切换共用处置段的物理矩、现金支撑和资金门槛，按普通状态的实际权益还原终端价值。普通固定策略区段按官方 Funding 日历分段，以共享物理矩、支撑和资金门槛反向连接各段。Funding 取联合现金与后继，非零结算窗口复用同路径时序误差界；恰为零的结算只推进游标。每段按实际权益生成已认证的节点和插值界。各时间节点共享一次物理生成元稀疏递推，各自累积 Poisson 权重并独立停在自己的截断界；权重表和矩缓冲区由求解器资源预算准入。遇到跨越策略或结算边界的非零 Funding 时间窗，或区段无法认证时，回退财富续值。发布诊断分别给出 Poisson 截断、二阶对数余项和 Funding 时序的上界；截断误差在区段和现金跳转上保留一阶与二阶的交叉项。发布仍使用完整区间作准入，分项上界不与其重复相加。模型输入区间与算术舍入的进一步归因、其余合法域、强平证明以及一般 FSP 边界仍待完成。


完整截断行的所有后继已由同一参考策略覆盖时，生成元可将逐事件率和经济奖励接回已有行。否则，共同前向传播对完整枚举的截断行保留已知出边，把被省略边的质量送入独立吸收状态。物理处置生成元预留已完成处置的终态；若达到资源边界，只将同一策略已证明无后续财富变化的空白终态认证为吸收行，所有已生成的入边仍保留原事件率与逐标记现金。普通策略按共同访问质量排序新候选状态，零权重候选仍需单独估值。一般边界的相容续值区间及按区间宽度和扩展成本排序仍待接入。


Binance 私有流的 `CALCULATED` 独立触发强平保护和账务复核。该信号本身不提供最终结算金额。带已识别强制委托原因、原生成交标识、价格与数量的交易所成交，按同一账本成交标识入账；历史和私有流重复回报共用去重。强制成交原因随成交及经营账务归档保存；缺少客户端委托标识的回报只能按账本中已确立的精确成交身份恢复归因并补齐费用。费用缺失仍由核账处理，剩余本地订单只能凭其各自的权威回报结清。完整终端处置的财富上界不正时，内存续值标记负无穷；正概率日历跳转和完整生成元的可达路径传播该标记。持久化发布用独立的破产行索引保留该信息，读取已证破产的精确行时报告负无穷并拒绝以其他财富行插值。逐仓核账保留钱包、未实现损益、账户其余权益和仓位风险回报自身的 Mark 区间。风控维护保证金检查用该 Mark 区间重估逐仓权益下界。逐仓触发和实际清算现金的预测事件律仍待实现。


## 当前收敛状态（2026-12-10，PR #880）

本节是现行状态的唯一摘要，历史段落只记录当时事实，不构成当前实现合同。生产经济目标为完整自融资净财富的期望对数增长。当前已合并实现仍把正财富区间端点和 Funding 游标放在 `ModelState`，因此相同物理状态可能因财富位型不同而重复建行。规范生成器不含聚合叶或资源后备；`Unbuilt`/`Missing` 的续值为 `Unknown`，依赖该值的动作不可估。生产发布入口要求已核账财富。`wealth=None` 的线性分数仅供非经济统计/预测消费者使用，不得进入普通报价发布或经济排序。

2026-12-11 计算收尾（分支 `claude/r4-compute-closeout`，未测试，遵照维护者要求）：财富维度由累计奖励矩约化取代。发布的行是物理状态（无财富坐标，`Representatives` 不再按财富建行；财富插值、财富单元合并、包围单元读数及财富续值回退均已删除）。每个普通区段与处置段在物理生成元上传播累计现金的一、二阶矩（`value::reward_moments`），事件现金在生成时按（行，后继）聚合为 R=Σλ、D⊇Σλd、Q⊇Σλd²、现金包络、最大 |d| 及资金门槛（`RewardEdge`，不保存逐事件标记），一步为 m₁←(R c+D)/Λ、m₂←(R s+Q+2D c)/Λ。发布片携带各时间节点的矩、全路径现金支撑、资金门槛与 Funding 时钟耦合（`ReleasedMoments`）；决策在自身财富 w 读取：log 区间取 Taylor 余项、全路径对数区间与 Jensen 上界之交，时间插值按该 w 的斜率界，读数区间作为独立误差进入 ε。全路径终端财富上界不正为已证破产（−∞），下界不正、资金门槛不满足或余项不可证均为 Unknown。矩区段不能认证时整个发布为 Unknown，不再回退。行值仅按暴露财富给出供参考策略提议使用。居中对数值求解器与 Schur 约化不再在生产路径上，按文件所有者删除原则保留（`allow(dead_code)`）。破产：反向邻接工作队列 O(N+E)，前驱只有在其余正速率后继均有限或已破产时才为 −∞；日历跳与读数先分类全部正权重分支；支持集按每个库存分别分类（Keep 在某库存破产而计划有限时该处不约束最小 B，计划破产而 Keep 有限则排除，二者皆破产为 Unknown）。

2026-12-11 后修订（PR #882 评审）：撤销「资源截断行按退出估值并执行退出」。计算资源不足只保留不确定性：`Unbuilt` 行保持 Unknown，Core 不再因此停止报价或减仓（删除 `Decision::exit_boundary`、`RELEASE_EXIT_HALT`、`ReleasedPiece::exits`、`exit_basis_sha256`；SNAPSHOT 119）。处置估值保留可从任意起点求解的 `disposal_from`。

已知未完成项包括有挂单的截断状态的有限边界（对数效用下无偿付下界时不存在）、破产扩展值、财富依赖事件律下的插值（当前回退为精确财富行）、解析小模型验证、真实生成元非零项、峰值内存、构建/传播时耗和实际经济机会覆盖的目标环境测量，Linux release build，以及 inline WS 竞争路径的端到端验收。当前任务遵照维护者要求不运行测试、不编译。未取得的运行数据不得以估算代替。

本轮继续删除了仅对无财富状态有效的货币终端求解、旧刷新误差及候选刷新枚举、风险/资源加权打分，终端统一调用 `covered_closeout`，Funding 统一推进财富与日历游标。旧设计专属测试随被删接口移除，相关保留夹具改为财富状态，均未运行。`ReleaseSolve` 只保留真实日志消费者需要的深档分支规模。发送时刻在签名编码完成、最终窗口复验之后由传输交接记录，先持久化 Sent 再处理同轮回执。区间精确加法保持中性现金循环的财富键，WealthKey 反序列化验证正有限财富。

本轮静态检查为变更 Rust 文件语法解析、旧符号与调用点核对和 `git diff --check`。这轮源码未取得编译、测试或目标环境运行结果。

唯一数学：[FINAL_SYSTEM_DESIGN](FINAL_SYSTEM_DESIGN.md)。权威：[SYSTEM_INVARIANTS](SYSTEM_INVARIANTS.md)。现行状态以上述「当前收敛状态」为准。以下历史段落保留当时事实，不再作为执行合同。「本轮源码更新」「基线调用链」「基线缺口」三段为历史取证，其中被后续 PR 关闭的条目以「当前交接」为准。

## 配置合同收敛（工作树，基于 `6f260e9c`）
本工作树的版本为 STATE 221、MODEL 62、SNAPSHOT 122。Core State 更新覆盖模型字段删除及账户库存域的重放语义变化。旧实例保留原 WAL、快照和账务材料，由对应版本读取。新实例用新目录、新 WAL 和新授权。


| 已删除 | 生产消费者与来源 |
| --- | --- |
| Live 授权中的 `quantity_decimals` | `mm-mkconfig.py` 从 Binance `LOT_SIZE.stepSize` 推导数量精度，写入合约规则。 |
| `maximum_book_levels` | 每侧保留容量取自已验证快照的实际非零档数。增量仅更新连续覆盖区间，超出快照档数时丢弃最深档并同步缩窄覆盖，保护清扫只使用已知深度。 |
| `maximum_orders` | Core 用有效 exchangeInfo 中的 `MAX_NUM_ORDERS` 约束新增订单和报价风险。缺少有效证明时停止新增订单，存量责任继续参与撤单、减仓和核账。请求保护按活动、未决和待结算订单的不同标识去重，再计入每侧一个潜在报价。 |
| `maximum_commands` | 报价更新按 Binance 订单上限为旧单撤销和新单提交预留命令记录，再扣除实际未决命令。保护计划按活动订单生成撤单，另可处理持仓减仓，独立于普通报价命令余额。 |
| `maximum_frame_facts` | 删除 Core 对规范事实帧的统一条数限制。恢复按 Binance 历史接口每页最多 1,000 行分批，资金费分组保持独立；WAL 按记录字节保护持久化边界。 |
| `maximum_sources` | Core 按规范化协议来源校验 Frame，序列、水位及去重记录随首次出现的来源建立。未知私有事件使用共享来源。深度和其他公共传输独立记录心跳，恢复时从两种来源中的最高 epoch 延续。 |
| 模型与部署配置中的 `maximum_order_lots` | Core 的普通报价候选域和发单前检查使用合约规则的 `max_quantity / lot`。候选还受资金余量与模型估值覆盖约束。模型 schema 为 61。 |
| 模型与部署配置中的 `maximum_inventory_lots` | Core 以已核账权益、可用保证金、当前保证金分档、退出成本及可能成交的未决责任推导库存域。发布和前台共用此域，并检查发布表的库存和 gross 覆盖。 |
| `minimum_spread_ticks` | 正价差是盘口结构条件。Core 与公开学习继续拒绝零或负价差。 |
| `maximum_spread_ticks` | Core 与公开学习直接读取交易所价格域的最大价格并转换为 tick，沿用原生产生成器的上限公式。 |
| `maximum_market_age_ns`（模型支持与 `public_learning.support`）、`MAXIMUM_EXECUTION_MARKET_AGE_NS`、`REFERENCE_PERIOD(S_PER_TTL)` | 按数据源有效性：Official Mark 至其最早可能交易所事件时间加连续性界 `MARK_CONTINUITY_NS`（`markPrice@1s` 两个发布周期），并受时钟证明约束；深度沿用传输健康。决策适用期为其读取的最早来源有效期（`review_ns`），延迟决策、风险意图、决策 worker、学习切面保留与 Official-Mark 接收连续性改读它。Mark 价格支持域由交易所 `min_price`/`max_price` 推导（`MarketSupport::of_limits`）。 |
| `price_move_bps` 压力情景、`CapitalAuthorization`、`OperatingConstraints` | 偿付与处置由已核账财富、保证金分档与退出成本直接给出；`mandate.operating` 只表示 5x 逐仓单向的运营授权。 |
| `maximum_reservations`、`maximum_windows` | 一次请求跨越的窗口数由 Binance `recvWindow` 上限 60000 ms 与该维度窗口推导；在途预约由准入时对每个可能窗口的官方容量检查约束。 |
| `DEFAULT_QUEUE_CAPACITY`、`MAXIMUM_BATCH_RECORDS` | 入口队列按字节准入：每条记录按其实际保留字节（解码结构与堆分配，`Record::retained_bytes`）入队计费、出队退还；公共与私有流各占可用内存（Linux 实测未预留余量加回队列自身占用，否则物理内存）的一半，互不挤占；超额即识别缺口（公共重订阅、私有停止）；broker 队列由请求容量推导；每轮批处理仅受排空时间约束。 |
| `server_uncertainty_ms`、5 分钟时钟检查、3 次失败、2 s 重试 | 每次 `/fapi/v1/time` 往返夹出偏移区间，`clock_check::calibrate` 给出不确定度（区间幅度 + 1 ms 分辨率 + 寿命内的内核最大调频 500 ppm 漂移）与证据寿命；寿命满前重测，失败在一个准入周期后重试，证据过期未替换或区间整体落在 `recvWindow` 外时锁存停机。 |
| `maximum_pages`、`refresh_ms`、`full_refresh_ms`、`full_spacing_ms`、`commission_refresh_ms` | 加载时推导（`derive_recovery_cadence`）：轻刷新取健康期内最长可续期周期；完整核账在 `full_valid_ms − health_ttl_ms` 到期，事件提前触发；最短间隔为通过全部请求预算检查的最短周期（二分）；佣金按完整核账证据有效期重读。历史分页读到完成，每页经预算准入，周期受 `maximum_cycle_ms` 约束。 |
| `timeout_ms`、`ping_interval_ms`、`silence_timeout_ms`、`reconnects` | 加载时推导（`derive_network_timing`）：超时 = 准入上界；轻刷新与 ping 共享健康余量 S，取使官方预算占用最小的分割 `p = S√b/(√a+√b)`，并低于核账周期、行情健康与 Binance 一分钟 ping 上限，且须装入消息窗口；静默 = ping + 超时；重连不计次，每次连接经官方连接额度准入。 |
| `ValueVector.running_risk` | 价值是终端财富效用，不另设运行风险分量或系数；BBO 跳变仍须两侧经济 BBO 可识别。 |
| `public_learning.execution_latency_seconds` | 公开拟合的衰减下限取实测接收时钟分辨率。 |
| `learning_import` 和两个导入 CLI 参数 | 新实例从自己的账本形成学习状态。同实例保留现有检查点与 WAL 恢复入口。 |
| `mm-mkpolicy.py --from-config` | 账户负责人提供新实例的显式 Live 授权，配置生成器及 Rust 继续校验。 |
| 固定退避倍增次数 | 请求账本按实际节流次数倍增，使用现有冷却上限进行饱和截断。启动恢复与正常记账共用窗口计算。 |

已将 WAL 批提交默认值统一到 Core。配置生成器从目标目录磁盘派生 WAL 预算，Rust 拒绝缺少该值的配置并按运行时可用空间复核。已删除 `execution.recovery.retained_since_ms`，核账起点仍受账户起始边界与账本水位约束，并校验 Binance 历史保留窗口。

轻量刷新和完整核账按现行生产调度共同使用，配置缺少 `execution.recovery.light` 会被拒绝。

Binance USDⓈ-M 官方文档分别规定行情连接每秒最多 10 条入站消息，命令 WebSocket API 的 ping/pong 每秒最多 5 条。命令握手消耗 5 IP 权重，订单计数按 UID 与 REST 共享，IP 权重池按官方重叠规则计账。生成配置的 `ws-connect-local`（300 次/5 分钟）与 `ws-message-local`（10 条/秒，覆盖全部连接，是按连接规则的保守聚合）取官方值。Broker 的消息窗口由同一进程的流 worker 共享。行情流现按连接滚动计数 ping/pong，并为响应服务端 ping 保留一个额度。命令连接和部署只读探测分别按官方 5 条/秒检查自动 pong，超限关闭底层 TCP，交易命令的未决责任沿用既有 Unknown 处理。两个本地窗口仍生效。 [行情流协议](https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/websocket-market-streams/Connect) · [命令 WebSocket API 限流](https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/websocket-api-general-info#websocket-api-rate-limits)

深度簿有效期来自本路连接、快照和增量连续性。普通报价与模型恢复核对原生 Mark 的事件时间、接收时间及官方时钟证明，Mark 有效期按其发布连续性界。Funding 预测绑定同一 Mark 更新，额外受其结算窗口限制。

减仓拒绝目前按回执区分账户限制、可能的执行未知和需要核账的确定拒绝。Binance `-2022`、`-2024`、`-4118` 的确定减仓拒绝在同一持久回执事务内使持仓确认失效。继续减仓须有在拒绝之后启动并成功完成的完整核账。同一持仓下，同一减仓动作在拒绝之后启动的完整核账成功后再次被明确拒绝时锁存撤单保护。持仓改变时按新事实重新计算。重试受完整核账的准入与退避、交易所请求额度和未决命令约束。

审计修正（PR #882 评审）：准入上限按 网络 + 决策（5 ms SLO）+ 落盘/交接（100 ms）拆分，网络超时 = 余量，前台决策预算即决策份额，无正预算不启动搜索；入口队列按记录实际保留字节准入，公共/私有各占一半可用内存；资源截断行不再按退出估值或执行退出（保持 Unknown）；财富插值仅在同一相容单元内认证（同一物理状态与 Funding 游标、同为续行或同为退出边界、两端终端财富严格为正），否则切分为 Unknown；经济价格代理下的非正财富只判 Unknown，不再标记为已证破产（删除 `RowStatus::Ruin`）。已证破产按类型化价值处理（`economic_value`：Bounded/Extended/Ruin/Unknown）：结算层证书来自处置终端的整笔平仓净财富非正，经正速率转移（其余分支均有上界时）向前驱、切换与各段传播；候选读到破产行即被排除，Keep 为破产时选取有证有限下界最大的计划（`BaselineCertifiedRuin`），无则 Unknown。

误差预算按实际产生的误差来源分配（`ErrorBudget`，只收紧主导来源）。仍保留的配置：`health_ttl_ms`（行情与账户）、`maximum_cycle_ms`、`maximum_admission_ms`、`lease_ms`、`full_valid_ms`、`countdown_ms`、`delivery_budget_ms`、`model_lifecycle.recovery.cancel_ttl_ns`、`MAXIMUM_DRAIN`（50 ms）与流失败退避（250 ms 倍增至 10 s）；它们是授权/安全时限或尚未推导的调度常数，见 PR #882 的缺口说明。`cargo check --workspace --all-targets --locked` 无警告；`cargo test` 的失败项与基线对照见 PR #882；尚无 Linux release 构建或现场测量。

## 规范收敛（2026-12-10，分支 `claude/r4-canonical-convergence`，基于 main `d856aa10`，合并 `codex/r4-dynamic-equity` `f873132b`）
本节取代下面「最终收尾」中关于聚合后备、残差细化与数量断点的条目。验证只有编译：按维护者指示未运行任何测试。
- `c27d8310` P0 数量证明冲突：规范行是 `Leaf::whole`（无界盒），`breakpoints::same_rows` 因此对整侧返回 `[minimum, maximum]`，一个数量的值被当作整侧的值。删除 `control/breakpoints.rs`、`decide_lot_by_lot`、`quantity_intervals`、`BreakpointCut`、`Coverage.proven/proof_work`、`LevelCount.proven`、`LiveScanCoverage.quantities_proven/breakpoint_proof_work`；`select_over_support` 并入 `decide_over_support`。现在每侧每个合法整数数量都直接估值。新增回归测试 `canonical_rows_value_every_lots_of_a_side`（未运行）。
- `83b781ab` 规范生成器唯一表示：删除 `Leaf`、`Integration`、`ArrivalFlux`、`TiltSlope`、`stay_weights`/`stay_weight_slopes`、`entered_stay`、`exp_divided_difference`、`Projection`、`with_exact_axes`、`canonical_exhausted`、`add_class/split/merge/siblings_of`、`ParentArrivals`、`horizon_seconds`、`ModelState::digest/features`、`kernel/refine.rs`、`decide::comparisons`。新增 `Representatives { nodes: Vec<Node>, by_state, anchors }`，`admit` 资源拒绝即错误，`build_rows` 中断后余行 Unbuilt、读不到律为 Missing，不回退。`ReleasedTable` 改为 `rows: Vec<ModelState>` + `rows_by_state` 排序索引，`project` 二分精确查找（热路径不再计算 SHA）。暴露枚举未完成时记 `exposure_ended`，刷新视为覆盖缺失。私有成交预测（`forecast::solve`）用 `Representatives::counting` 在规范生成器上求解，`exact_leaves` 改名 `queue_states`（报告键 `by_queue_states`、`log2_queue_states`）。
- `ed4c9ffc` 普通 WS 写不再每单开 `order-write` 线程：Trader 在零等待授权守卫下内联发送，非阻塞取回执（`CommandSender::take/abandon`）；保护/恢复 REST 写保留工作线程。listenKey 续期移出私有流读循环，每个私有会话一个 `listen-key` 保活线程，读循环只检查其失败。`model_lifecycle/host.rs` 观察队列的 `Arc<State>` 经核对保留：各 learner 的 `observe(before, after, event)` 读取前后两个状态。
- `a237b1b6` 合并动态权益分支：财富坐标与 Funding 游标进入规范 `ModelState`（serde，拒绝未知字段）；对方分支的叶投影/类叶路径不再存在，财富状态就是自己的规范行。`Switch` 每行一个状态，未越过普通 Funding 边界的财富状态无后继；`funding_jump` 把每个规范行移到其已资金后继行；`admit_funding_successors` 在节点表上登记。`improvement_split` 不在 Funding 时钟窗内切分并计入片段包络（移植自对方工作树最后一处未提交修改）。
- `36ed9caa` mkconfig 删除已退役 `statistical_confidence` 拒绝（Rust `PublicLearning` 本就拒绝未知字段，mkconfig 每次新建该策略）；两处 lint 残留。
- `3b0cd5ac` 43 个 crate 根不可达的 `pub` 收窄为 `pub(crate)`/`pub(super)`。
- 验证：`cargo check --workspace --all-targets --all-features --locked` 无警告；`cargo clippy --workspace --all-features --all-targets --locked -- -D dead_code -D unused` 无错误；`python3 -m py_compile` 通过 mkconfig/mkpolicy/report。未运行测试；WS 内联发送是安全路径改动，未在任何环境执行。
- 版本：STATE 203、MODEL 57、SNAPSHOT 116。部署必须新实例、新 WAL。
- 仍未完成：规范可达状态的实际规模、非零元、内存与目标机资源测量；资源不足时只有 Unknown（没有有证投影）；发布侧暴露与条件分区比较复用同次 staged 候选，最终发布不再计算并丢弃一次 selection；读路径（`order-identity`、`account-read-ws`）仍按请求开后台线程。

## 最终收尾（2026-12-10，分支 `claude/r4-final-closeout`，基于 main `62f0c58d`，已推送，PR #878 未合并）
提交（按顺序）与实际验证，没有一项是生产验收：
- `3575edf7` 恢复 main 的 Linux 构建：`background::note_stopped` 恢复原职责（后台线程上停止中的单元计数、记 STOPS/LAST_STOP，供 `Unit::record` 与 `BackgroundStatus::stopped`），`resource_pressure::check_solver_memory` 调用者保持；市场律测试夹具的维度统一来自 `MarketFeature::law`/`test_values`/`test_weights` 与 `Model::test_minimal/test_quoting`。验证：`cargo zigbuild --target x86_64-unknown-linux-gnu --workspace --all-targets` 通过；macOS `cargo build --workspace --all-targets --locked` 通过；新增单测通过。
- `840fc8c2` 安全退出责任替代所有者 `exit_reserve` 比率：`State::exit_liability` = 减仓侧覆盖簿扫价滑点（不含自有挂单，×名义乘数）+ taker 费储备；保证金义务、隔离维持+退出、FundedExposureBase、清算停机、健康 `maintenance_and_exit`（未知为 None，`valid()` 要求 Some）全部改读它；期望退出成本仍在 V 的处置终端。`Contract` 删字段并 `deny_unknown_fields`；mkconfig/mkpolicy/README 删除。验证：macOS 构建通过；mm-core 过滤测试 6 过 2 败（两败在 origin/main 已存在）。
- `5c5a35a8` 删除固定 3000 ms Official-Mark 年龄门（`PriceBandGate`、`Config.price_band_gate`）：`State::current_official_mark()` = Mark 流无已识别缺口且最新接收即该 Mark；报价边界、财富、终端处置深度改读它；可能生效前失效的订单由命令结果律（-4016/-4024 已归为确定未下单）与相位模型计价。验证：macOS 构建通过。
- `1382a24a` 拆分 `statistical_confidence`：模型选择（公共 Hawkes 试用对 Poisson 约化、Official-Mark 条件价格响应对零预测）用前瞻得分的符号；再估/重发布（Hawkes Wald 距离、触价律、公共服务层、Official-Mark 偏离、队列过滤资源参考）用 `statistics::departure_identified`（DerSimonian–Laird 矩估计：标准化偏离平方和超过自由度）；未观测前史当时用确定性平稳期望作界（`StationarySubcriticalHawkesExpectation`，语义错误，已由 `0f44f415` 改为条件均值初始化）。`chi_squared_quantile`、`comparison_bound`、`PublicLearning.statistical_confidence` 删除，mkconfig 拒绝旧字段。注：提交说明写的 model schema 56 有误，实际为 55。验证：macOS 构建通过；mm-core `statistics/service/response` 过滤测试 9 过 1 败（`moments::the_tilt_response_is_the_derivative_of_the_tilted_chain`，未调查是否为既有失败）。
- `b5a85646` 发布求解终止：剖析（release 构建，`engine_rig` 正双侧机会测试）发现 `build_rows` 让一个叶在「已建行」与 Missing 之间无限交替直到发布期限；Missing 在一次构建内吸收，`band_rows` 在冻结不再增加点时停止；穿越盘口的触价位移标记按不可能事件条件化。验证：release `engine_rig::` 7 过 8 败——6 个仍为 `publication deadline`（剩余耗时来源未定位），1 个 `health cannot bypass complete account reconciliation`，1 个其他；**正双侧机会 → Desired/Attempt 尚未在真实决策链上证明**。
- `a35a57fd` 线程放置：按目标机允许 CPU、`/sys` 物理核/SMT 拓扑与 `/proc/interrupts` 决定是否给事件线程独占物理核（≥2 个完整物理核才绑，选中断最少者，兄弟线程空置，其余线程在其余 CPU），源码不指定 CPU 号；状态 `learning.background.placement`。已核实后台阻塞等待（`wait_for_slot`、`wait_for_replay`）只在学习/观察线程上。未编译、未测试。
- `bd431ad2` FIFO 资源拒绝率 = 拒绝 ÷ 过滤评估（`queue_filter_evaluations`、`queue_filter_refusal_rate`）。未在目标机测量，因此未实现任何状态合并或近似（收尾 §9 要求先有实测瓶颈）。未编译、未测试。
- `98268775`：`STATE_VERSION` 198→199（合约、健康与 Mark 门的持久格式已变）；R3 节号注释改指现行规范；本状态页初版。
- `6dd2c6b2` select 精确数量断点对逐 lot 穷举的三个对照测试（内部最优、最大尺寸边界、截断搜索保留已估正计划）。未运行。
- `cf287cd1` macOS/Linux 编译修复（`import_offered` 的 fingerprint 按用途泛型；placement 拓扑代码仅 Linux）。验证：`cargo check --workspace --all-targets` 与 Linux zigbuild 通过。
- `7e71e19f` 叶不是自身父叶（到达点只来自其他叶）；`b81ef2b4` 后继状态订单代数的精确 α-重命名（保持相等、次序、相邻与锚点）。验证：release `engine_rig::` 仍 7 过 8 败（7 个 `publication deadline`）；叶内积分点从最多 48 万降到 ≤27、标记 ≤405、单行 0 ms——叶内闭包爆炸消除，超时另有原因。
- `0f44f415` 价值发布：
  - 超时根因（CPU 采样 + 停止判据探针）：Schur 约化路径的 13 行系统（Λ≈1/s，视界 599 s）数值预算 1.85149361e8 低于不可消除的终端误差 1.85149378e8，节点永远不能停止，26 万步空转到期限。修复：约化在数值预算不超过「终端误差 + 2·s·half(1+κ)」时以 BoundOverBudget 拒绝；通用传播在任一未完成节点的单调误差已超预算时停止并交回有效部分界。
  - `PoissonTails` 改为 Fox–Glynn：众数起递推、截断与归一化误差认证、S/M1/M2（阶乘矩）正项反向累计、L 以下闭式、O(1) 查询；已完成节点退出传播循环；pmf 同表。
  - 规范状态直接求解：`Representatives::canonical` 为发布与处置表示，每个规范状态一行、只建一次、权重为一；资源拒绝后续行为为 `Unbuilt`/`Unknown`，没有聚合叶回退；发布表按规范状态精确查找。价格保留为精确坐标：手续费按价格逐档取整、保证金分档，严格仿射平移不成立。
  - Amend 被接受时旧代数已离开 → 场所拒绝（不安装）；参考 Amend 到 0 手被拒绝（同 Post）。
  - Hawkes 未观测前史：平稳条件均值 Λ=(I−B)⁻¹μ(x)、E[h]=Λ·E[g] 在首次观测协变量时初始化记忆（`MarketState::omitted_prehistory_from_ns`）；原「上界」证据改为前史截点 `PrehistoryCut`。
  - 验证：`cargo check --workspace --all-targets --locked` 无警告。在规范模式与 Amend 修复之前的 release `engine_rig::` 为 7 过 8 败、全部不再超时、15 个测试 0.72 s 跑完（7 个 `invalid replacement generation`——即上述 Amend 缺陷，1 个 `health cannot bypass complete account reconciliation`）。规范模式及 Amend 修复之后未运行测试；Fox–Glynn 对照测试最后一次在 x=599 失败（参照 pmf 自身误差超过旧容差，容差已改，未复跑）。
- FIFO 饱和点核对：`saturated_tail` 的饱和量 = r + 该档全部外部量 ≥ A + r + B，价格响应按观测饱和成交的联合标记条件积分，不随 FIFO 饱和截断；未改。
- 基线：origin/main `62f0c58d` 的测试本身约 61 个失败（exchange-connectors 36/111），原因含夹具标的不一致、请求计时策略、命令窗口成本缺失、发布期限等；按维护者「不需要修复测试」指示，此后未继续修测试。
- 版本：STATE 200、MODEL 56、SNAPSHOT 113、control-learner-v70、trader-learning-v18。部署必须新实例、新 WAL。
- 未完成：正双侧机会 → Desired/Attempt 的真实决策链证据；规范状态及不同财富区间数量、生成元非零项、内存与目标机资源测量；资源不足时由 `Unbuilt`/`Unknown` 传播，不做聚合回退；生产闭环及目标 Linux release build；东京只读验收（需维护者授权，不发普通单）。旧 Relative γ/W* 经济模型不属于当前合同。

## 历史交接（2026-12-09，main `9cea4122`）
- R4 最终审计（r4-reviews/r4-final-audit.md）列出的缺口已全部以 PR 关闭并合并：跨市场参考流删除（#850）、搜索顺序与上一赢家（#852/#853）、参考策略深档（#857/#867/#868）、数量精确断点（#861）、无界成交量尾部 Bin(V,p(V))（#851）、相位断点 k=1..n（#854）、REST 审计与账户/持仓读走 WS（#856）、报告 markout/盯市对照/私有延迟（#859）、无来源常数（#858/#862/#863/#864/#866）、数据驱动标记分桶与 trade_lots（#872）、Jeffreys 尾部成功率（#873）、得分增益按遗忘衰减（#874）、深度不平衡档数 L 数据驱动并删除 imbalance_levels（#875/#876）、撤单删失按交易时间归属（#869）、Mark 基差量化到价格原子（#860，支撑只取决于原子范围，保证金逐位不变）。
- 版本：STATE 198、MODEL 54、SNAPSHOT 113、CANDIDATE 30、control-learner-v70、public-market-learner-v15、trader-learning-v18。部署必须新实例、新 WAL。
- 开放 PR：无。每次合并后 `cargo check --workspace --all-features --all-targets` exit 0、无警告；按维护者要求未运行测试。
- 最终复审（r4-reviews/r4-final-audit-2.md）：代码无阻塞；runbook 的 mkpolicy 命令补 `--command-key`（已修）；background_allowance=0 单独报错（已修）。跟进已由 #877 合并：QR-Hawkes 上限改为拟合参数（只接受超过舍入的下降，记忆界读协变量域上确界 cap·σ(w₀+Σ|w_k|)），批量拟合截止 min(到 T 剩余一半, 窗口时长) 并报告求值次数/CPU/终止原因；删除 MOMENT_RESOLUTION（求到舍入水平、报告误差）；标记先验不重复计数已核实并写入文档；`event_offset_ms` 删除。七类断点反例测试与 58 处 R3 节号注释未做（按维护者要求不写/不跑测试）。
- 下一步：部署方案报维护者（不部署、不发单，等批准）。
- 当时待决定的 exit_reserve、Mark 年龄门、statistical_confidence 已在「最终收尾」处理。

## 最终收尾交接（未验收）
执行 [最终规范收尾](FINAL_SYSTEM_DESIGN.md#r4-最终收尾最快相容通信与机会覆盖)，保留当前 PR 工作，A0/A7 先确保完整 check/test 及已知正 B 真实端到端；A0/A4 并行 ws-fapi 普通命令接管、REST 调用清单及流核验，A3 精确断点/优先搜索，A1/A6 联合信念/尾部/服务和价格校准，A2 完成参考/Schur/兼容增量价值，A5/A0 终端与授权责任。按依赖合并，#411 清理旧普通 REST 发送与无消费者代码，#408 运行完整测试和目标机测量；不设独立统计任务、不未经批准实际发单。新增要求均 NotVerified，用户只读 RTT 不是下单性能证据。历史状态记录不覆盖本段。

## 并行交接（2026-12-10，main `b18be391`）
八个工作包各有独立 worktree 与文件所有权；子会话只开 PR，负责人独立审查后合并，每次合并后 `cargo check --workspace --all-features --all-targets`（不运行测试，包括单个 rig 测试）。所有权：`control/execution.rs`（唯一 FIFO 原语）、`control/kernel/phases.rs`、`control/model.rs` 与测试夹具归 A6 公共；η 唯一原语 `learning::{ForgettingRate,trust_region_step}` 归 A6 私有；§5.4 计数/签名块唯一原语 `kernel/moments.rs` 归 A1；generator.rs 的 Observable 块与 `ahead_bound` 归 A0。快照 schema 号在合并时取 main+1（当前 105）。审查报告：`~/Projects/mm-r3-work/r4-reviews/`。
- 已合并（截至 main `2dddcb60`）：此前各包，加 ws-fapi（#814/#821/#829/#833/#835/#836/#839）、Core 队列过滤确定性预算（#819/#828/#840/#843/#844）、无消费者代码处理（#841）、私有价格倾斜导数与 Learner 接线（#842/#845/#847/#848/#849，检查点 v17）、公共流按原生序号去重并删除 PUBLIC_IDENTITY_WINDOW（#846，STATE_VERSION 190）。A2（#407 价值）完成；#808 无净收益关闭。所有 PR 只做了 cargo check，测试未运行（按维护者要求）。
- R4 最终验收核对（/Users/beluga/Projects/mm-r3-work/r4-reviews/r4-final-audit.md）发现的缺口，正在补：跨市场参考流仍是生产特征（A6 公共，按 R4 §1/§3 核实后删除）；实时搜索顺序先单侧后双侧、未优先上一赢家（收尾第 16 行）；参考策略在模型状态上无深档支持；数量精确断点仅逐 lot 穷举；无界成交量尾部整行 Unknown；相位断点选择无调用者；REST 逐端点审计清单；报告缺 markout、盯市 vs 风险代理对照、按侧未分辨计时、#408 若干测量行；mkconfig 的 trade_lots/imbalance_levels/0.99 与 3/4 份额来源；official_mark 的 32/32/4096 等上限来源；注释中 R3 §16/§17 引用。
- 已决定：#791 撤回——stress 上限已在 decide 合法域内（现为 check_live_plan → check_risk_at → FundedExposureBase::check，#803），改为只加反例测试，并把 Abandoned 命令的具体原因带入 omissions 文本（A0）。η 稀有成员问题选 (c) 证据驱动拆块，单独 PR（A6 私有）。 自有挂单两界（#816）：Core 维护上界（含未确认/在途）与下界（只含确定在簿）；合法域与发送边界的支持域门两界都要过；决策侧市场协变量与控制切面只扣已确认上簿的量、不因两界不一致降级——在途命令的效应由内核相位律表示；只有 Learner（learning_window、touch_depth、exit_value）对两界不一致的档位删失（A6 私有）。
- 后续：#411 退役对照见 #411 评论；剩余无消费者代码（moments CountMoments/JointFills、generator from_csr/Horizon、forecast tilt_fill_marks 等）由 A0 逐项接线或删除；A6 公共核 input.rs 公共源去重窗口 256 的来源；#408 目标机测量按 OPERATIONS“#408 测量索引”。
- 历史配置审查记录：固定 Mark 年龄门与所有者 `exit_reserve` 比率已由后续提交处理。当前偿付与处置约束见 `SYSTEM_INVARIANTS.md`，不将旧 Relative γ/W* 经济模型作为合同。

## 本轮源码更新（历史取证，已合并；后续变化见「当前交接」）
- `select::optimize_live_quotes` 直接读取 `ReleasedTable.command_phases` 和发布条件分区，不再调用 `ProductionLaw::from_model`。发布后台产生并持久化相位律，快照 schema 97。按责任类排序的 `rows_by_class` 用二分定位同类叶；`ReleasedReader` 在每次搜索前确定时间节点和价值跨度，每个候选共用。
- `reference::for_each_candidate` 以迭代器生成单侧选项和双侧组合。取消单侧候选数组与价位数组，逐对资源检查。深档支持以切面覆盖簿与逐距离暴露共同确定，有覆盖的更深档不再被中间缺证据档阻断。模型内反应仍仅知道已跟踪自身档位和最优档，完整多价位状态演化待继续处理。
- 实时报价状态在搜索未覆盖或竞争候选上界触及获胜下界时标记排序未证实，优势区间上界为正但下界非正时标记数值未分辨。
- 未入账库存支持的候选合并分别取各支持点优势区间的最小下界与最小上界，并向外留出浮点余量，继续要求候选在每个支持点均可估。
- 决策搜索保留的已估值候选和遗漏记录在数组增长前进行资源准入与可失败分配。资源限制中止后保留已完成候选的结果，Keep 本身完成后才允许发布部分搜索结果。候选内部命令及诊断字符串的分配仍需进一步纳入资源核算。
- `pipeline::StageCut` 在搜索开始时构造真实 cut 的 FIFO 与命令未应答相位后验，所有候选共用。展开后继前进行 checked count、资源计数及内存申请检查。即时应答不再保留零质量的未应答分支。完整单侧提交后状态转换缓存仍待实现。
- `forecast::step_forecast` 每套律只建立一次 CSR 与可估子结构，各经济矩复用，只替换奖励向量。数值误差超过解析分辨率时返回预测缺失，由 Learner 记录。目标订单由实际 cut 和所选计划确定，不再从 stage 的第一个潜在分支取订单，避免即时拒单分支导致漏标签。各矩使用共享稀疏结构与 Poisson 尾矩的多列递推。预测失败时保留真实曝光并记录预测缺失。
- 经济切分已改由 `refine::propose` 提出、按同一求解器完整评价后接受（`publication::economic_split` 已删除）。完整原方程残差界、同一动作比较、资源收益选择及兄弟叶合并仍以 R4 §5 为准逐项核对。
- `value::choose_uniform_rate` 从严格正保持概率的最小可表示 Λ 起步，检测交替增量后，对比最小核与 Λ=2·max 离开率的完整递推工作量并选核；正式递推独立计算两种尾界及舍入界。快慢约化（Schur）已接入生产：边界层交接（#787）、按（可用掩码, 段长）的实测成本与拒绝缓存（#789/#802/#805）、误差界数值检验。兼容增量价值 δV（FINAL_SYSTEM_DESIGN 第 26 行）经推导无净收益，未加入生产（#808 关闭：单区间精确仿射强迫等价于完整求解从该点重启；一次传播内仿射强迫需第二个 Krylov 列，每步成本翻倍而收益仅为 tail 早停的对数项；常值强迫在 T 附近和跳跃后证书超预算）；刷新用完整同一求解器加 #813 的按决策沿用判据。待做：目标机性能测量。
- 私有成交条件价格残差仍按冻结曝光窗口成熟并保存为诊断。跨窗口残差不能直接作为单事件跳价目标，已移除该生产倾斜及其实现。生产价格标记暂用公共联合规律，窗口级倾斜参数拟合和反馈尚未实现。已接入真实队首 Keep 生命周期的条件服务校准，采用删失二项似然，并在对应条件下展开 FIFO 服务量。无条件覆盖仍为 Unknown，推广到其他队列位置采用独立于队列位置的结构假设。服务条件使用侧、相对距离及数量，并假设给定这些条件后服务分配独立于公共价格标记。成交与盘口来自不同数据流，本地接收帧的前后盘口不能作为同一交易所毫秒价格变化的证据，同毫秒联合校准仍待接入。成交量范围缺少联合标记质量时返回 Unknown，包含尚未覆盖的几何尾部，不能把已观测质量归一化为完整分布。实际覆盖率仍待核对。
- 成交量枚举在构造有限区间、无界尾部已观测支持和已解析标记数组前检查工作量与内存，区间长度使用溢出检查。普通成交量为零时服务量确定为零，无须查找条件服务校准。无界尾部缺失质量仍会导致该转移行 Unknown。
- 资源不足分类覆盖 `try_reserve` 的 `solver resource exhausted`，成交标记展开在增长前检查预算并处理分配失败。
- 后台冻结预测与标签采用相同的授权终点。基础和校正预测分别保留可用结果，失败或不可实现的预测记为缺失，真实订单曝光继续形成标签。双侧联合预测按边缘概率和联合成交量界核验，不可实现时保留单侧曝光。
- 双侧生命周期标签中的保留订单也记录 cut 时的队首证据，并在真实成交归属和竞争命令检查后参与条件服务校准。服务校准仅接受单个公共成交的事件帧，普通成交量必须为整 lot，以匹配生产单笔标记的条件；多笔成交帧仍参与其他生命周期记录。聚合成交编号的内部值只有区间证据时保持未确定，端点匹配才作为归属证据。旧持久标签缺失新增的队首证据时不用于该侧校准。服务样本所需分配失败时保留原有拟合及版本。
- 服务校准样本版本区分单笔成交条件。恢复时丢弃无法确认条件的旧服务统计，其他学习状态与真实账务保留；旧的未成熟标签缺少单笔证据时也不进入服务拟合。模型 schema 48 防止旧服务律继续作为当前模型使用，发布时不会把旧 schema 的执行律复制到新模型。跨缺口恢复仍核对其他历史证据，不将失效的旧服务样本数作为新统计的下限。
- 服务校准 checkpoint 恢复现对每个 cohort 与区间做严格验证，拒绝无序或重复条件、非法区间、重复区间、非法概率及与区间计数不符的观察/删失计数，避免损坏持久数据进入删失似然计算。
- 终端处置深度、触价深度和成交回报延迟的更新已纳入后台求解依赖，模型参数相等性也比较这三项，避免新规律被误判为未变化。处置深度按已覆盖停留累计触发更新，具体调度频率及性能仍待目标机测量。
- 最优档移除与新增证据、深档条件证据的变化和撤回也触发后台求解，并纳入执行律相等性比较，确保新队列规律有发布消费者。
- 成熟价格残差块数已加入 `ExecutionInputs`，能触发候选执行律刷新；这只保证新诊断参数进入候选模型，联合标记倾斜的生产消费者仍未实现。
- 恢复后执行律更新采用逐条件服务行、FIFO 进入 cohort、队列移除校准、价格残差侧块、费用表及命令操作的证据下限；仅对历史缺口所涉及的参数块保留已验证安装律，其他当前覆盖的统计仍可更新发布。刷新构建失败时仍保留整份安装律并记录拒绝，避免发布不完整候选。
- Learner 私有 checkpoint 的当前结构已移除所有会将必需字段缺失静默补为零值/None 的 `serde(default)`；仅保留与 `skip_serializing_if` 配对、当前序列化本身会省略字段的默认反序列化。恢复仍依赖 `control-learner-v59` 身份及既有 WAL 重建流程。
- Learner checkpoint 身份升级为 `control-learner-v59`。队列服务样本版本、最优/深档证据修订号、联合触价标记、处置/触价深度修订号、冻结价格残差块列表及双侧冻结数量均不再迁移旧字段或默认补证据，也不再以 `i64::MAX` 补出缺失数量。旧身份/结构进入既有 WAL 重建流程，历史账务和未决责任仍由 Core 恢复；若 WAL 无法完整重建，Learner 明确记录历史缺失。
- 删除受接口变更替代的 value/forecast/decide/publication/snapshot 局部旧测试及仅测试使用的 TailRule/anchor 字段。其他旧测试和被替代代码的全库清理尚待完成。

## 基线调用链（历史取证，当前差异以上述源码更新为准）
1. Learner 在模型发布时调用 `engine::local_continuation_from_facts`：合同 X/M 约束（`OperatingConstraints`）、Official Mark 风险证据、覆盖 (T, T_g] 的 Funding 证据（`HorizonFundingEvidence.disposal_cutoff_ns/disposal/after_disposal_earliest_ns`，T_g 之后的费率界取 `FundingHistory::rate_bounds`）。Learner 对下一次及其后每个窗口在 T_g 前结束的常规结算给出预测（`7a06351f`）：第 k 次以当前场所预测为先验，按同一 lead band 过去预测对其后第 k 次结算的误差做组间/组内方差收缩，支撑为这些 k 步误差的 95% split-conformal 区间（样本不足时用场所费率上下限），现金按同一证据。
2. `engine::release_from_facts`：真实 cut → `ProductionLaw::from_model`（条件链按冻结 Hawkes 参数与暴露证据完全相等时复用 `ConditionCache`，`efd85ff7`；release 与每个决策共用）（A6 条件链、相位律、触价/队列/Mark 律）→ `pipeline::cut_condition`/`stage` → `decide::exposure` 定义暴露叶 → `RowEconomics`（Maker 费用，处置段加 Taker）→ `publication::refine`：同一投影上 T_g→T 的处置终端 G（`release.rs`）、Funding 跳跃（条件均值费率，包络为费率支撑最大偏离×2，加结算窗口时序项）、中心化增量均匀化（`value.rs`）、按条带的反应式参考策略改善（`improvement_residual` 全域 ρ≥−界才接受）；跨度预算从 `money_per_lot_tick` 起，时间允许时四等分细化。上一版同模型、同 tick 的已证参考策略作为起点（`ReleasedTable.reference`）。
3. 结果为 `ReleasedTable`（叶、节点值、可估掩码、跨度/插值误差、奖励包络、约束、tick、operating_end、改善次数、参考策略），写入 `ControlSnapshot.continuation`（`ContinuationApproximation::Released`），随 WAL 持久化，SNAPSHOT_SCHEMA_VERSION 94；`validate` 核对约束与发布时间一致。
4. 实时决策 `select::optimize_live_quotes` → `decide::decide`：`reference::for_each_candidate` 流式枚举合法联合 plan（不构建双侧笛卡尔积；Keep、单侧、双侧顺序，每个 plan 先计一单位工作量，逐个 stage 后立即估值，资源耗尽时已估 plan 保留、以 `OmissionSubject::Search`/`SearchBudgetEnded` 记录并标 search_incomplete；价位为价差内、最优价及最优价后方 1..=`Domain::behind_ticks`：深度队列律在该侧有暴露的连续距离且在切面覆盖簿内（`Domain::behind_at_cut`），新单的前方量由 `pipeline::track_own_levels` 取切面簿该价位外部可见量；发布内的参考策略改进在模型状态观测上无深度簿，behind_ticks=0，只保留自身已跟踪档位的 Amend）（含请求窗口剩余额度 `ControlInputs::admitted`、方向/Amend/Cancel 权限、引擎报价合法性），每个 plan stage 后读表 Q=j+wᵀV，A=Q−Q_Keep，B=A−ε_num，取最大正 B，否则 Keep；Unknown/不可估只排除自身（`Omission`）。未入账成交使库存只知支撑时，对支撑内每个库存估值并取最小 B（`decide::least_over_support`）。→ Desired/Diff 经 `plan_from` 与估值转移一致性核对。
5. 生效先于回执时（`awaiting_receipt`），回执按当前相位全部应答率到达，相位照常老化（`market_events::commands`）。

## 已删除（#411，`d70c25b1`）
`control/search.rs`（区域搜索）、`kernel/private.rs`、`kernel/tail_bounds.rs`、`joint_fill` 旧事件树（Event/ConditionalEvent/TerminalLaw/propagate_until/经济复审）与其 Change 变体、旧 select 评分器及 PostRow/Cause/RowCommand、终端退出与 LocalReview 续行路径、`TerminalExitEvidence` 消费、旧 SMDP 后台 `need/short_of_need`、无读者字段。残差叶细分（`ConditionLeaves::split`）无生产消费者，已删除，取证见 `b77da3b0`。
之后（`e8cba057` 及本次）：`joint/response.rs` 无调用者的 FIFO/跳动/传播辅助函数与 `FifoEventSupport`，`ConfirmationLatencyLaw::answered_point`/`point_cdf`；命令律中无事件律读者的 `direct_answered`/`direct_thinning`/`direct_resolution`、`cancel_gone`（拒撤重发时间律）、`request_timeout_seconds` 及 Learner 的直接应答草图与 `resend_law`（事件律只读完整解决时钟 `answered`、结果份额与尾界，直接/查询两支均已含于 `answered`，拒撤后重发由反应策略产生）。模型 schema 45。

## 基线缺口（历史取证；已关闭的条目见「当前交接」）
- 深度档位队列已实现：Learner `DepthLevelStatistics` 在相邻带时间戳深度更新之间按距最优档的距离 d 统计外部可见量净减（移除）、净增（新增）、外部手·秒与跟踪秒（最优档到过、有打印、自有量变化的价位不计；迟到打印/自有变化整窗撤回），发布为 `QueueRemovalEvidence.depth`（模型 schema 46）；`QueueRemovalLaw::depth_rates` 给 κ_d、α_d，未跟踪距离为 Unknown。模型状态 `own_level` 记录自有订单（否则在途/保留替换单）价位落后最优档时该价位外部可见量（cut 取覆盖簿，快照 schema 96，生成元特征 15 维）：按 κ_d/α_d 演化、前方按 ω 移除；被持有（有外部量或自有驻留）时触价移动/空档移开越过它的标记按条件剔除；最优档退到该价位时交接为 `touch_lots`，最优档越过自有价位时原最优档量成为自有档位；落后最优档的新挂单以在途演化后的该档位为起始前方量。成交联合标记：对齐器（`TradeImpacts::settle`）把成交与同毫秒 BBO 变化作为一个节点（此前同毫秒有报价即跳过，触价移动的成交全部未对齐、该质量既不在移动律也不在成交标记中），同一主动方同毫秒多笔按撮合顺序由近及远分解（每笔事前最优价为其自身价格，非末笔把静止侧最优价移到下一笔价格，末笔承担其余变化）；双方主动或缺数量/类别的节点不可识别，生产在同通道同区间以已识别打印的联合标记律代替（声明近似：可识别性与标记独立），成交量范围缺少联合标记质量时为 Unknown，包括尚未覆盖的无界尾部，无任何已识别打印时亦为 Unknown；不可识别份额未进入单独报告。扫入被跟踪自有档位的打印、最优档未跟踪（簿无覆盖）时仍为 Unknown；真实生命周期条件服务分布已接入，未覆盖条件域保留 Unknown。
- 基差律与触价移动律未按条件叶细分；相位数前瞻选择未实现。
- 发布在 Learner 线程同步执行（不在 Trader 热路径）；决策热路径的 P99、资源与覆盖均未在目标机实测。
- 反馈闭环已接线：自有标签成熟 → `ExecutionLaw`（命令律、队列移除 ω、费用残差、处置/触价深度、回报延迟）→ 候选模型 → 新 release → 下一决策读取；无端到端集成测试。
- 条件叶：release 做 §4 残差细化（`a38421ee`）——每叶每通道按暴露加权中位数提出观测分位切分，以同一比较点（本 cut 的决策）求解，保留动作差变化超出双方数值误差且单位计算量最大的切分，无变化即不切；分区 `ConditionPartition` 随 `ReleasedTable` 发布（schema 95），决策在同一分区上建链。叶校准 c_ie=(β_e+N_ie)/(β_e+B_ie)（`780aa17a`）：暴露点记录结束停留的各通道事件数，β_e 取各叶 Gamma–Poisson 边际似然最大点，基础律（β→∞）不劣于它（超出舍入）或不足两叶或计数未记录时 c=1。细化循环为 `decide::refine_condition_partition`（release 以墙钟计每次求解成本、在截止预算内运行），由 `residual_refinement_keeps_splits_that_move_the_action_differences` 测试（接受移动动作差的切分直至无可切、动作差未超误差保留粗分区、剩余时间不足三次求解或 Unknown 求解保留粗分区、无截止不细化）；整条 release_from_facts 仍无端到端测试；Learner 事件归属（`add_stay`/`count_same_instant`）由 `condition_exposure_attributes_each_event_to_the_stay_it_ends` 测试，`record` 的资格条件（同参数、同模型、覆盖、无间断）未单测；同刻事件归入该刻结束的停留（声明近似）。
- 私有校准现状：队列移除 ω（含自身前瞻误差学习的 η）、命令结果/应答时钟、回报延迟、费用残差、成交条件价格残差 δ 均已发布，其中 δ 仅作诊断，尚无窗口级联合校准消费者。费用残差此前虽发布但无消费者（`MakerFee::with_fee_residual_law` 无调用者），现由 `release_from_facts` 的 Maker 费率（普通与处置经济）在同一官方费率表下施加；不同费率表下测得的残差不施加。成交预测不在决策路径：Trader 决策不再 stage 预测（此前选出正 B 后同步重建条件链并多次中心化均匀化，资源错误可使已有经济资格的订单被整体改为 Unknown）；Learner 在 WAL 回放中以决策所读切面（`decision_cut`，模型与发布哈希须与决策一致）调用 `State::decision_fill_forecasts`，工作量为发布求解上限与复核跨度一半，分别保留基础与校正预测的结果，记录各自失败次数及最近错误，准备阶段和曝光提取失败也各自记录，同时保留 without_point_forecast 汇总。该函数对所选计划（无正 B 时为 Keep）重新 stage，`forecast::step_forecast` 在同一联合律下（生产律与基础律：基础队列移除赔率 ω=1）冻结每个在场订单至首个成交打印/触价移动的 P(F>0)、E[F]、E[F²]、E[F·(M_end−M_cut)]（终点为复核时刻，跨步漂移由同一链累积），`PrivateCalibration::decision` 据此开标签，成熟后更新 δ 与前瞻误差。δ 以 `ExecutionLaw.price_residual` 保存，生产价格标记采用公共联合规律，待实现基于完整冻结曝光响应的倾斜参数拟合。两个在场订单由同一链联合求解（P(双侧成交)、E[F_bF_a]）；另一侧为保留订单时开双侧标签（`other`，Fréchet 检查计入 two_sided_unrealizable），双侧均有命令时分开开标签。零成交标签经 observe() 在触价移动处、由干净核账覆盖成交历史而成熟并计分；有成交标签（打印结束步、私有成交按原生成交 id 归属、终点取复核前最后 ticker 中价）成熟并为该侧 δ 增加一个块。原以记录内冻结预测驱动的三个标签测试随字段删除（#411），无替代测试。缺口：引擎真实回放（订单接受→成交→终态结算）无测试夹具；尚缺基于冻结窗口联合预测的私有价格响应参数拟合。旧 `Evaluated.command_fill_forecast` 与 `control::fill::FillMoments` 已删除（#411）。
- §8 队首实际服务量已使用删失二项似然拟合条件分布，样本覆盖、其他队列位置推广及完整条件 X 响应仍待核对。§12 折扣统计 η 的成熟 log score 一维优化仅公共 Hawkes 有（`joint/online.rs`），私有块未实现。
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
真实单/双侧在簿率（授权时间与可观测时间分母）、空档原因、库存损益与 BBO 风险代理对照、成交/撤单/补单、队列、markout、预测 T/C、费用/Funding、净财富、条件误差及新发布消费。按真实依赖与样本不确定性评估是否继续；不设固定 500/2000 笔门、固定利润或收益保证，不据缺少正样本断言市场无 edge。所有者事先批准资本、保护及停止标准；没有授权不能上线或增加风险。阶段一可 PASS 而阶段二 NotVerified；后者不能伪造，真实证据到齐才关闭 #408/总合同。旧实例的风险记录按原版本保留；新实例以专用动态权益和独立保护授权启动。

## 记录规则
每个工作包记录：base→SHA/PR、负责文件、实际消费者、数学/协议/编译证据、已删除项、当前覆盖与阻塞、下一步。历史仅保留 Git；最终只有数学、权威不变量、当前实施与运行/部署手册，不另写旧算法或过渡方案。

### SOLUSDC 动态权益与授权责任（历史状态，现行合同见本页顶部）

历史实现记录曾包含相对风险权重讨论。现行生产经济目标仅为完整自融资净财富的期望对数增长，旧风险/请求/资本秒价格不属于经济评分。真实账务统计、压力情景、动态账户权益、授权及独立保护仍是生产责任。


历史记录：当时对数财富生产接线尚未完成。该状态已由后续实现替代，当前接线范围见顶部摘要和源码。


历史记录：处置深度 Model 57 保留各成交量成本区间。生产财富与 Funding 后继的当前状态见顶部摘要，终端与遗漏路径证书仍需按现行规范审计。


规范财富坐标已从交易者核账切面接入，BBO 与交易所 Mark 在初始化时按同一切面换算。普通联合事件和已可解析的资金费后继用对数增量；候选比较保留该坐标，发布表只按规范状态（含财富键）精确读数。Funding 以日历序号扩展后继，缺少财富节点时只标记不可估。T_g 尚无剩余义务的完整净财富证书，持仓账务、Funding 时钟窗和资源拒绝仍需闭环验证。最新通过打包的快照是 c6fc4188，早于这些改动；正机会夹具在 GTX 修复后已进入求值，但实际截止仍返回 Unknown。


Core State 203 移除了新授权中的风险偏好、请求价格和资本秒价格，配置迁移只承接批准的压力幅度。规范财富估值在外部资金流、成交和 Mark 变更后使用新的已核账 BBO 财富切面。Snapshot 116 的前台读值要求精确财富键。仍待完成的生产资格包括 T_g 未结责任的净财富区间、非零宽度 Funding 时钟窗的价值证书、有限资源下的可用值以及整条实盘准备链。

财富截断的认证必须覆盖被截去的事件路径。若从当前财富 W 出发，遗漏路径的概率上界为 p，且这些路径的最终净财富经证明都落在正区间 [L,U]，则它们未计入的期望对数增量落在由 0、p·log(L/W)、p·log(U/W) 决定的区间内。仅有 Poisson 尾部概率不能提供该证书。若正下界无法成立，现有尾部概率不能排除无界损失。Funding 的时间误差也必须界定两种事件顺序造成的全部净财富差异，包括后续处置，单独界定当次 Funding 金额不足以作证。最小名义金额、离散手数与保证金档位会让两条相对敞口相同的路径具有不同的后续合法行动，因此当前实现保留绝对财富坐标。

同一策略段且与其他资金费边界分离的时钟窗，现按跳转前后两个闭合财富域认证。固定日历跳转在窗内移动时，两侧半群的变化分别由窗口长度乘以 `最大离开率 × 续值跨度 + 最大奖励率` 控制。跳转前的续值跨度同时覆盖资金费效用区间，跳转后的跨度沿用已有终端误差。结果以跨度误差计入发布。资金费时间窗横跨策略或其他日历边界时仍缺少相应证书，未闭合的财富行保持不可估。

处置阶段中，实际库存为零、没有在场订单且没有仍能开仓的请求时，后续财富增量精确为零。尚未收到的成交回报或已发生的指令结果不改变这一定值，因为联合事件在实际成交时已计入库存、价款和费用。这类状态在价值生成元内吸收，避免展开纯市场后继，实盘核账与 Watchdog 的义务照常保留。仍有库存或可执行订单的截止状态需要独立的净财富证书。

每个资金费阶段只保留一个已结清处置续值行。进入该行前，联合事件按路径的实际权益计入对数增量。进入后库存为零且无可执行风险，资金费与处置的后续增量均为零，故市场、绝对权益和待回报记录可以从这一求解行的键移除。该归并不适用于普通交易阶段或仍有经济责任的处置状态。

Snapshot 115 的生产序列化移除了旧的风险和资源权重。旧权重示例只在单元测试构建内存在，且不会写入快照。普通生产价值发布依赖核账财富及完整对数转移，统计预测仍可使用现金分量。Snapshot 114 依旧需要原版本解释，新实例建立新的发布快照。

对截止时仍持仓且盘口覆盖完整的模型状态，现按当时可执行的保护性 IOC 触价估计剩余责任。只有不存在其他未决成交、整笔剩余仓位在保守取整后的外部触价深度内、保护性限价能够成交且官方费率在截止时有效，才计入该终值。终值以截止切面的价差和 taker 费用估计净财富，和截止前已成交的现金流分开。该估值不描述之后实际发单的价格、延迟或成功概率。深度不足、未决订单仍可成交或净财富区间越过零的状态依然不可估。

若处置策略按交易所规则选择 reduce-only 市价退出，截止终值也可使用现有扫单深度律。仅当 tick 和 lot 基准一致、整笔数量处于实测成本支持内，且模型中没有正概率的部分成交分支时，才使用完整成交的成本区间计价。费用和对数增量沿用同一套净财富计算。该支持描述已建模的盘口，不能保证实盘扫单全成。

后续参考策略的 Post/Amend 路径现用同一联合事件结束后的动态财富核对现有模型保证金与费用责任。按该路径的 Official Mark 换算权益，比较保守的权益下界与持仓和在途订单责任上界。无法覆盖的路径使相关参考动作不可估，策略不会借用未观测的路径状态改选动作。现有 Core 本地发单门继续承担完整的账户核账、压力、退出及请求额度检查。模型参考策略尚未覆盖这整套门。

已经在途的全量保护性减仓，可以与纯回报义务共存并按截止切面估值。若仍有挂单或能够开仓的未决指令，则继续要求相应终值证书。新提交减仓仍须通过现有可观测处置条件。个别终值行缺少合格依据时，只传播这条行的不可用性；预算拒绝和其他求解错误仍由发布统一处理。

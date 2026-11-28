# 实现状态与实机证据

[最终设计](FINAL_SYSTEM_DESIGN.md)定义生产合同。[验收](MATHEMATICAL_ACCEPTANCE.md)规定每项实机证据的取证方法。2026 年 11 月 28 日的源码基线已把生产路径整体切换到 ControlSnapshot 合同，并删除了旧的逐订单经济求值、固定期限续行图、逐决策 socket 协议、发布构建器与动作证据格式。本基线只通过了 `cargo check --workspace --all-features`；目标机现场验收、真实账户事实、执行律识别和盈利均为 NotVerified。

## Binance 合同接线状态

最终设计 §2.1、§2.2 定义 Binance 可观察数据、账户、REST 与订单合同。`apiTradingStatus` 进入账户完整恢复证明和每次轻量健康刷新：解析器要求顶层 `isLocked` 为布尔值，锁定状态会使完整恢复失败或触发轻量刷新升级，畸形响应不能续期账户健康。`rateLimit/order` 进入完整账户恢复证明，响应数组逐维解析并与本地订单计数预算的窗口和容量核对。`fundingInfo` 与 `fundingRate` 已有 REST 查询入口和分页器（按 `(symbol, fundingTime, rateType)` 去重，满页重叠续查，页预算耗尽或无进展时不能证明完成）；该分页器尚未接入后台恢复调度、持久检查点或模型消费，Funding rate 行只是费率/结算时点观测，实际结算只从 `/fapi/v1/income` 的身份化现金事实入账。生产目标只使用 BTCUSDC 市场观测；跨合约私有事件从目标合约策略事实中隔离并触发账户风险刷新。目标账户权限、合约过滤器、限制状态、账户配置及实盘订单路径仍须用官方当前文档和目标账户响应验收。

| 范围 | 当前源码 | 待验收 |
|---|---|---|
| 公共市场 | 独立公共 Learner 从已提交 Core WAL 的聚合成交与盘口协变量预热并在线递推 QR-Hawkes（解析指数记忆、状态依赖 sigmoid 基线、深度失衡协变量、类别/几何尾部标记律）。预热在留出数据上与泊松基准比较并检查时间重标定；在线挑战者、现任与泊松参照在同一后续观测前瞻评分后晋升。连续时钟资格不足的收据结束覆盖段。检查点身份 `public-market-checkpoint-v12`，候选版本 14，窗口身份 `public-runs-v3`，发布文件 `public-committed.json`。Trader 的 `MarketState` 按模型律推进记忆、从规范盘口刷新协变量、在覆盖缺口降级，并在 `MarketRecovered` 后从静止重形成。 | 目标机上的持续前瞻评分、覆盖缺口恢复与资源占用；批次观测律仍未进入生产。 |
| 自身执行 | `ExecutionBelief` 对活动订单和未决命令维护低维条件信念：按价扣除自身显示量后的前方外部深度区间、是否已在交易所静止、是否有在途命令。局部核用同价 FIFO 降维 S = A + r 推进成交。执行律的服务比例和激活延迟由控制 Learner 从真实尝试、确认、成交与终态识别，未达识别授权声明的样本数前保持 [0,1] 或声明上界区间。 | 真实账户上的服务比例与延迟识别、撤改竞态、部分成交与迟到回报。 |
| 核与数值 | `control::kernel` 对一步随机步长算转移行：双侧标记 QR-Hawkes 首达（高斯–勒让德节点与误差包络）、无成交触价迁移危险率、复核期限截断、Funding 结算截断；每行携带概率与时长区间、各自身订单成交区间、标记变化与 §8.2 奖励向量。所有量用外向舍入的 `Interval` 包络，不枚举隐藏公共路径。 | 独立数值复核与真实行情上的有效区间覆盖率。 |
| 经济控制 | 控制 Learner 从市场样本分位边界、授权库存网格和队列类别构造约化状态空间，按经验失衡转移和核的转移行组成嵌入链，用 Howard 策略迭代求解固定续策的向量平均收益与相对值，加终端修正，在冻结证据窗口上更新乘子，发布 `ControlSnapshot`（schema 3，含价值合同）及其资格四项与不可行标记。Trader 的 `select::decide` 在当前切面生成主动集并按 E[r − gτ + ΔH_T] 的标量化分值区间排序：下界超过基准上界才选中，否则 Unknown 或基准。`State::decide` 产出带证书的 `DecisionRecord`，`apply_decision` 复核序号、时钟、模型与快照身份、执行签名和期限后准备命令；增险命令要求快照资格或识别准入。Core 发送复验独立保留。 | 账户 Shadow 上的完整决策链、有效排序比例与 Unknown 原因分布；Real 识别与经营资格。 |
| 学习与发布 | Learner 两工作器同进程（`learner-evidence`）。控制 Learner 检查点 `control-learner-v1.json.gz`，发布 `control-model.json`（Model schema 1）与 `control-snapshot.json`，状态 `control-learner.json`，留存确认 `retention-v3.json`。Trader 每个生命周期 tick 核对合同指纹、授权终点与授权指纹后以 `InstallModel`/`InstallControl` 安装；模型故障锁存时在结清后 `RetireModel`。 | 目标机上的发布年龄、求解耗时、内存与 WAL 留存。 |
| 恢复 | Core 状态版本 108：检查点与 WAL 恢复模型、快照、最近决策、记忆形成时刻、识别周期与账户义务。Learner 从持久水位继续消费。活动订单、待核账终态和未结命令索引从权威表派生。 | 当前格式的实际账户切换、故障恢复、交易所核账和耗时。 |
| Real | 私有全量回报、TRADE_LITE 和历史成交回补把交易所 Maker 标记和成交时钟送入权威账本，同一成交身份只记一次。只读 `operating-report` 按两处平仓核账切面重算交易现金、Funding、合格 Maker 名义成交率、净利润率与净 Edge，识别单成交单列。真实发送受独立授权与 watchdog 保护。 | 三路交易所字段一致性、授权起点捕获与跨重启归集、真单识别、真实净财富。 |

## 当前实现

Core 从权威表派生活动订单、待核账终态和未结命令索引。资金和敞口、盘口、主动集和保护撤单直接读取活动订单。账户恢复核对活动订单及未决发送，只有缺少交易所记录的待放置零成交订单需要检查历史委托证据。市场状态和执行信念在同一事务内随事实刷新。

决策路径：事件应用后，Session 在 `tick_model` 和事实触发点调用 `Engine::decide`。`control_inputs` 要求模型已安装、市场未降级、盘口与 Mark 在支持域声明的新鲜度内、记忆预热时长已过、价差与 Mark 在支持域内、库存为 lot 整数且在支持域内、官方费率可用；双边合法手数由 LOT_SIZE/MIN_NOTIONAL、支持域、授权净/总敞口和账户可用保证金共同给出（公共 Shadow 无账户时不设保证金上界）。候选评价失败的项目记入 `omissions`，请求余量不足的候选同样省略。决策证书只在持有发送授权且选中非基准候选时产生；增险候选在快照资格不允许经济动作时只有识别授权准入的最小合法量 Post 可以准备，并由实验预算预留。Keep 或 Unknown 时若独立风险检查拒绝活动单的可达敞口，按 `cancel_ttl_ns` 排定保护撤单。

快照有效性：Trader 在 `decide` 前核对快照绑定已安装模型、经营授权指纹和有效期；超期后决策被拒绝，保护与核账继续。Learner 每次求解绑定当前 WAL 水位、市场律身份、执行律、授权与乘子，`CalibrationEvidence` 记录完整残差、插值半宽、覆盖观测数、已观察市场格数和收敛结论；未观察的市场格以观测最多的格替代并写入说明。

资格：`statistical_scope_valid` = 市场律已合格且执行律已识别；`operating_budget_valid` = 最近完成窗口未连续超过授权次数低于底线；`model_risk_valid` = Kolmogorov 损失触及界 g_R·剩余时长/B² ≤ ρ_max；`snapshot_valid` = 求解收敛。四项同时为真才允许经济动作。

公共 Shadow 没有官方费率：Learner 发布模型但拒绝求解快照（`contract lacks a fee schedule`），Trader 决策以拒绝计数。账户 Shadow 具备费率与保证金事实，才能验证完整决策链。

### 2026-11-28 设计细化的落地

| 条目 | 源码 | 状态 |
|---|---|---|
| §4 成交与深度共用潜在服务量 | `ExecutionBelief::observe_trade` 只按服务比例收紧前方区间，`condition` 以显示深度作上界，两者不相加 | 已实现，NotVerified |
| §6 结构成交危险率修正 λ_F = λ_F^struct·e^δ | `ExecutionLaw.fill_log_correction`（截距项，n/(n+n₀) 收缩，delta-method 区间）；`kernel::tilt_fill_cells` 在同一扫单内倾斜成交格并守恒 | 已实现，NotVerified |
| §9 误差放大界、连通性、库存退出时间 | `solve::reference_hitting_steps`、`expected_seconds_to`；`CalibrationEvidence.error_amplification/reference_reachable/inventory_exit_seconds`；相对值半宽 = 残差 × 放大 | 已实现，NotVerified |
| §9 有限期限价值合同 | `ValueContract::FiniteHorizon`、`solve::finite_horizon`；参考不可达或不收敛时发布，`gain` 为零 | 已实现，NotVerified |
| §9 归一化乘子与 OperatingConstraintInfeasible | 乘子按 Proj_D(λ+ηe/√(v+ε)) 更新，记录信号尺度与饱和；饱和且连续违反 → `constraint_infeasible` | 已实现，NotVerified |
| §11 识别信息增益 | 无资格且识别授权有效时主动集为最小合法量 Post，按成交概率的 Bernoulli 熵选择 | 已实现（低维近似），NotVerified |
| §11 记忆复用 | `State.carried_memory`：退役 epoch 的记忆在基底、标记映射、通道身份一致时随下一模型复用 | 已实现，NotVerified |
| §12 异步 WAL 回执再复验、保护计划复用、过载合并 | 普通命令的 Attempt 仍在写者线程同步提交后发送；无预持久化保护计划；无同档合并 | 未实现 |
| §14.1 自成交与资本收益 | 主动集拒绝跨越自身对手单的价位；`operating-report` 剔除自成交、报告资本占用均值与单位时间资本收益 | 已实现，NotVerified |
| §1/§3.4 可选 BTCUSDT BBO | 未接线 | 未实现（可选） |

### 版本与身份

| 对象 | 身份 |
|---|---|
| Core 状态 | `STATE_VERSION` 108 |
| 模型 | `Model` schema 1；SHA-256 由合同指纹、市场律、执行律、支持域、T、构建水位计算 |
| 控制快照 | `ControlSnapshot` schema 3（含 `contract`、误差放大、连通性、库存退出时间、`constraint_infeasible`） |
| 控制 Learner 检查点 | `control-learner-v1.json.gz`；合同指纹 `("control-learner-v1", policy, binding)` |
| 公共 Learner | 检查点 `public-market-checkpoint-v12`、状态 `public-state-v6.json.gz`、候选版本 14、窗口 `public-runs-v3` |
| 运行日志 | `decision_taken`、`decision_candidate`、`decision_refused`、`operational_rates`（events/decisions/chosen/unknown/refusals/sends/fills） |
| WAL 留存记录 | `core_checkpoint`：`public_learner_through`、`control_learner_through`、`archive_through`、`first_retained_sequence`、`retained_sealed_segments`、`wal_budget_used_bytes` |

### 订单与命令证据

实时私有回报和历史回补共用每批成交身份暂存。连接器与 Core 从规范帧和应用前订单代际派生同一组私有成交及终态。Core 核对实时与回补类型、成交身份、数量、价格、费用以及终态，载荷不符时保留权威账务并停用模型。私有终态与撤单式改单回报通过 Core 的订单索引查找已尝试且仍未决的命令。检查点恢复从权威命令表重建未结命令索引。终态记录使用共享有序映射，只有代际、累计量与账本未能核清的终态仍算未结义务。

### 重复计算与部署复核

- 经营报告在可用的早期检查点之后读取连续 Core WAL，也可指定独立档案，从创世段沿同一个读取器核验至保留段。设置经营起点的实例自动保留 Core 原始归档。离线交接在持有 Core 写者锁时复制和认证原始前缀。目标机交接与长期稳态回收仍为 NotVerified。
- WAL 归档按两个 Learner 报告的水位限制，从最旧合格段开始迁移。事故配额诊断与写入器共用活动目录统计；已封口事故可归档。目标机须核对中断恢复、提前封口、配额回收和文件系统总占用。
- Shadow 逐次决策写入有界异步运行日志，观察窗口单独报告日志丢弃。目标机仍需核对日志轮转、诊断过大和决策耗时分位。
- 控制 Learner 的市场样本水库、状态空间大小、求解轮数与耗时、发布年龄和内存在目标机待测。

## Issue 跟踪

2026 年 11 月 27 日在 GitHub 核实下列 6 项开放。各项仍有独立验收条件。

| 现行 issue | 未结验收 |
|---|---|
| [#239](https://github.com/highfreqymjz/binance-usdc-mm/issues/239) | 端到端交付、生产迁移、长期历史身份增长及遗留审计 |
| [#96](https://github.com/highfreqymjz/binance-usdc-mm/issues/96) | 公共覆盖、批次观测律、局部核与独立数值复核 |
| [#110](https://github.com/highfreqymjz/binance-usdc-mm/issues/110) | 单步奖励、固定续策向量相对值、终端修正、主动集、经营组合资格与独立风险的实机证据 |
| [#111](https://github.com/highfreqymjz/binance-usdc-mm/issues/111) | 真实自身订单的执行律识别、成熟标签、删失及识别覆盖 |
| [#238](https://github.com/highfreqymjz/binance-usdc-mm/issues/238) | 东京硬无发送 Shadow、输入覆盖、资源、归档及恢复 |
| [#262](https://github.com/highfreqymjz/binance-usdc-mm/issues/262) | 真实账户事实、执行保护、独立授权与 Real 现场验收 |

历史运行结果对应各自的发布与环境，见 [docs/evidence](evidence/)；它们属于旧路径，不改写为新模型的通过记录。[Execution.tla](../verification/tla/Execution.tla) 保留为独立的发送安全规约，TLC 结果待取证。

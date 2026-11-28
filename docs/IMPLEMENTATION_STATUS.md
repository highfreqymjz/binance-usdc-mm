# 实现状态与实机证据

[最终设计](FINAL_SYSTEM_DESIGN.md)定义生产合同。[验收](MATHEMATICAL_ACCEPTANCE.md)规定每项实机证据的取证方法。2026 年 11 月 28 日的源码基线已把生产路径整体切换到 ControlSnapshot 合同，并删除了旧的逐订单经济求值、固定期限续行图、逐决策 socket 协议、发布构建器与动作证据格式。本基线只通过了 `cargo check --workspace --all-features`；目标机现场验收、真实账户事实、执行律识别和盈利均为 NotVerified。

## Binance 合同接线状态

最终设计 §2.1、§2.2 定义 Binance 可观察数据、账户、REST 与订单合同。`apiTradingStatus` 进入账户完整恢复证明和每次轻量健康刷新：解析器要求顶层 `isLocked` 为布尔值，锁定状态会使完整恢复失败或触发轻量刷新升级，畸形响应不能续期账户健康。`rateLimit/order` 进入完整账户恢复证明，响应数组逐维解析并与本地订单计数预算的窗口和容量核对。`fundingInfo` 与 `fundingRate` 已有 REST 查询入口和分页器（按 `(symbol, fundingTime, rateType)` 去重，满页重叠续查，页预算耗尽或无进展时不能证明完成）；该分页器尚未接入后台恢复调度、持久检查点或模型消费，Funding rate 行只是费率/结算时点观测，实际结算只从 `/fapi/v1/income` 的身份化现金事实入账。生产目标只使用 BTCUSDC 市场观测；跨合约私有事件从目标合约策略事实中隔离并触发账户风险刷新。目标账户权限、合约过滤器、限制状态、账户配置及实盘订单路径仍须用官方当前文档和目标账户响应验收。

| 范围 | 当前源码 | 待验收 |
|---|---|---|
| 公共市场 | 独立公共 Learner 从已提交 Core WAL 的聚合成交与盘口协变量预热并在线递推 QR-Hawkes（解析指数记忆、状态依赖 sigmoid 基线、深度失衡协变量、类别/几何尾部标记律）。预热和前瞻评分已使用覆盖区间的标记计数似然和空批次诊断。预热与泊松基准比较，前瞻同时比较冻结的现任参数与泊松参照。时钟倒退或排序修正的成交结束覆盖段。检查点身份 `public-market-checkpoint-v15`，候选版本 14，窗口身份 `public-runs-v3`，发布文件 `public-committed.json`。Trader 的 `MarketState` 按模型律推进记忆、从规范盘口刷新协变量、在覆盖缺口降级，并在 `MarketRecovered` 后从静止重形成。 | 目标机上的持续前瞻评分、覆盖缺口恢复与资源占用。局部控制核仍用连续首达预测，批次预测接线待完成。 |
| 自身执行 | `ExecutionBelief` 跟踪活动订单、未决命令及公开档位给出的前方队列范围。局部核按同价 FIFO 推进成交。私有 Learner 按操作保留有真实收报时钟的确认延迟，记录缺少采集时刻的确认。经验分位数仅描述确认样本，物理生效的支持和前瞻覆盖尚未认证，执行律保持未识别。 | 真实账户上的服务比例与生效延迟识别、撤改竞态、部分成交与迟到回报。 |
| 核与数值 | `control::kernel` 构造双侧标记 QR-Hawkes 首达、独立到达的触价通知、复核期限及 Funding 边界。公共数量律只有主动方和手数。在成交价格条件律可识别之前，同一聚合通知的自有成交只发生在某一个价位，并保留零成交分支。Learner 在有覆盖的挂钟区间计入全部触价通知。 | 真实样本的价位条件律、成交与触价通知的依赖、Markout 和有效区间覆盖率。 |
| 经济控制 | 控制 Learner 构造约化状态空间和嵌入链，求解固定续策的向量价值，采用净利润主目标和成交额同分排序，在冻结证据窗口上更新约束影子价格，发布 `ControlSnapshot`（schema 9）。Trader 在共享首达时间和聚合成交数量分区内计算候选相对 Keep 的奖励及续值差。Trader 和 Learner 共用事件格的命令效应权重，缺少覆盖时返回 Unknown。`apply_decision` 复核模型与快照身份、时钟和执行签名，增险命令须满足快照资格或独立识别准入。 | 前瞻概率资格签发、未决义务的续值传播、真实终端处置律与账户 Shadow 决策链待完成或验收。 |
| 学习与发布 | Learner 两工作器同进程（`learner-evidence`）。控制 Learner 检查点 `control-learner-v1.json.gz`，发布 `control-model.json`（Model schema 4）与 `control-snapshot.json`，状态 `control-learner.json`，留存确认 `retention-v3.json`。Trader 每个生命周期 tick 核对合同指纹、授权终点与授权指纹后以 `InstallModel`/`InstallControl` 安装；模型故障锁存时在结清后 `RetireModel`。 | 目标机上的发布年龄、求解耗时、内存与 WAL 留存。 |
| 恢复 | Core 状态版本 111：检查点与 WAL 恢复模型、快照、最近决策、记忆形成时刻、识别周期与账户义务。Learner 从持久水位继续消费。活动订单、待核账终态和未结命令索引从权威表派生。 | 当前格式的实际账户切换、故障恢复、交易所核账和耗时。 |
| Real | 私有全量回报、TRADE_LITE 和历史成交回补把交易所 Maker 标记和成交时钟送入权威账本，同一成交身份只记一次。只读 `operating-report` 按两处平仓核账切面重算交易现金、Funding、合格 Maker 名义成交率、净利润率与净 Edge，识别单成交单列。真实发送受独立授权与 watchdog 保护。 | 三路交易所字段一致性、授权起点捕获与跨重启归集、真单识别、真实净财富。 |

## 当前实现

Core 从权威表派生活动订单、待核账终态和未结命令索引。订单事实按受影响的订单维护各价位自身显示量上界与双侧未结数量。未决改单保留旧价和新价的显示量上界，敞口只计算该订单一次。盘口与 Learner 共用显示量上界，敞口与占用保证金读取双侧合计。账户恢复核对活动订单及未决发送，只有缺少交易所记录的待放置零成交订单需要检查历史委托证据。市场状态和执行信念在同一事务内随事实刷新。

决策路径：事件应用后，Session 在 `tick_model` 和事实触发点调用 `Engine::decide`。`control_inputs` 要求模型已安装、市场未降级、盘口与 Mark 在支持域声明的新鲜度内、记忆预热时长已过、价差与 Mark 在支持域内、库存为 lot 整数且在支持域内、官方费率可用；双边合法手数由 LOT_SIZE/MIN_NOTIONAL、支持域、授权净/总敞口和账户可用保证金共同给出（公共 Shadow 无账户时不设保证金上界）。候选评价失败的项目记入 `omissions`，请求余量不足的候选同样省略。决策证书只在持有发送授权且选中非基准候选时产生；增险候选在快照资格不允许经济动作时只有识别授权准入的最小合法量 Post 可以准备，并由实验预算预留。Keep 或 Unknown 时若独立风险检查拒绝活动单的可达敞口，按 `cancel_ttl_ns` 排定保护撤单。

Trader 在 `decide` 前核对已安装模型、经营授权指纹和有效期。Learner 仅为有市场、标记价和转移观测的约化市场格定义代表点。配对核在共享首达分区内查询两侧同一剩余时点的续值，保留共同服务量下的 FIFO 顺序。后继强度使用每行到达时间和扫单量区间，候选与续值求解均保留可能跨及的市场格。无观测后继触发拒绝。公开触价迁移在配对评价中使用外部盘口。队列不确定时保留可达成交状态，超过局部状态预算时记录遗漏。配对核的条件成交分布、动作对公共盘口的反馈、撤改生效与失败的条件律仍待接入。

Learner 按 Post、Cancel、Amend 记录命令尝试后首个收到的聚合成交、触价变化、同刻成交与触价变化，或观察截止。观察截止以命令期限为准。单笔原生成交和 bookTicker 触价消息都须具备本地采集与有效交易所时钟证明，才能建立物理时间区间。匹配确认早于区间下界时计入该事件前生效或旧代际终止，明确拒绝单计。同刻事件的物理先后仍为 Unknown。Trader 和 Learner 使用同一前瞻资格记录，按操作、事件、时间区间和成交量范围查询命令权重。缺少对应证据或仍可能存在未决命令的候选返回 Unknown。现有点值 SMDP 只接受确定权重。当前统计仍用于诊断，尚不能从真实前瞻样本签发这些权重。

普通经济动作需要四项快照资格。有限期损失触及概率目前为 Unknown。明确配置 `operating_stress` 的授权可以使用独立价格压力资格，发布通过、超限或证据不足，并在候选准备及发送前复验。该途径的实机运行尚待验证。

控制 Learner 按已校验的 Core 学习批次推进水位，消费真实 Maker 成交的 1、10、60、300 秒标记价。记录关联订单世代和原始决策证书，要求可核验的成交时间、成交前标记价及已知费用。持久统计按方向和期限汇总成交量、标记价变动、毛 Edge 和费用。另按权威账本记录建仓至平仓的时长、已知费用下的净交易现金变化，以及重启、时钟中断或仓位跨零时的删失。条件联合核与前瞻校准仍待接入。

有限期价值按时间层和完整约化状态发布，保留双方队列类别。无法赋予条件概率的成交后继保留为多个可行转移，有限期近似计算各转移的续值范围并记录误差估计。平均收益求解要求已识别的后继权重。有限期离散化精度和实际处置成本仍待验证。

公共 Shadow 没有官方费率：Learner 发布模型但拒绝求解快照（`contract lacks a fee schedule`），Trader 决策以拒绝计数。账户 Shadow 具备费率与保证金事实，才能验证完整决策链。

2026 年 11 月 28 日在东京启动已有的公共实例 `binance-BTCUSDC-shadow-b18` 及其 Learner。运行中的不可变发布对应源码 `95f9b1b6457d2a133e609b5b4e4727b357a6b0c2`。实例配置关闭私有流、执行、控制 socket 和所有交易所执行能力。20 秒状态采样中事实序号从 1,268,693 增至 1,296,850，两次盘口均有效且公共源齐全。两次均记录 `public_ingress_overload`、`model_observation_unsupported` 和 `reconciliation_required`。旧版状态 socket 缺少完整验收使用的 `runtime` 字段，本次公共验收仍为 NotVerified。

### 2026-11-28 设计细化的落地

| 条目 | 源码 | 状态 |
|---|---|---|
| §4 成交与深度共用潜在服务量 | 以当前原始公开档位作为显示量上界。异步私有回报无法确认该档位是否含自己的挂单，前方队列区间因此保留公开总量。无覆盖时为未知。成交和深度不重复扣减，跨队列类别的区间保留所有可达类别。 | 命令生效时的队列与联合条件模型待完成 |
| §6 结构成交危险率修正 λ_F = λ_F^struct·e^δ | Learner 保留真实成交诊断，生产执行律的条件修正尚待校准及接入 | NotVerified |
| §9 误差放大界、连通性、库存退出时间 | `solve::reference_hitting_steps`、`expected_seconds_to`；`CalibrationEvidence.error_amplification/reference_reachable/inventory_exit_seconds`；相对值半宽 = 残差 × 放大 | 已实现，NotVerified |
| §9 终端修正 | 仅在相对值收敛、参考状态到达界可用后，对同一续策后向求值。候选逐个校验自己的后继状态和剩余时间 | NotVerified |
| §9 归一化约束影子价格与 OperatingConstraintInfeasible | 约束影子价格按 Proj_D(λ+ηe/√(v+ε)) 更新，记录信号尺度与饱和；饱和且连续违反则暂停当前策略的经营资格，合格窗口恢复后重新评估资格 | 已实现，NotVerified |
| §11 识别信息增益 | 对最小合法手数 Post 重新评价成交参数扰动，按可分辨的成交概率变化评分 | 有限差分近似，NotVerified |
| §11 记忆复用 | `State.carried_memory`：退役 epoch 的记忆在基底、标记映射、通道身份一致时随下一模型复用 | 已实现，NotVerified |
| §12 异步 WAL 回执再复验、保护计划复用、过载合并 | 增险 Attempt 使用 Core WAL 异步持久化，Driver 收到 durable 回执后复验账本、健康、授权和请求资源。纯撤单使用已持久化的准备记录，复验订单代际后开放发送许可，再异步落盘 Attempt。减仓保留发送前持久化。保护计划复用与同档最终状态合并仍未接入。 | NotVerified，待采集纯撤单延迟、单发送槽等待、在途成交及崩溃后核账证据 |
| §14.1 自成交与资本收益 | 主动集拒绝跨越自身对手单的价位；`operating-report` 剔除自成交、报告资本占用均值与单位时间资本收益 | 已实现，NotVerified |
| §1/§3.4 可选 BTCUSDT BBO | 未接线 | 未实现（可选） |

### 版本与身份

| 对象 | 身份 |
|---|---|
| Core 状态 | `STATE_VERSION` 111 |
| 模型 | `Model` schema 4。SHA-256 由合同指纹、市场律、执行律、支持域、T、构建水位计算 |
| 控制快照 | `ControlSnapshot` schema 9，使用带终端修正的平均收益续值 |
| 控制 Learner 检查点 | `control-learner-v1.json.gz`，合同指纹 `("control-learner-v8", policy, binding)` |
| 公共 Learner | 检查点 `public-market-checkpoint-v15`、状态 `public-state-v6.json.gz`、候选版本 14、窗口 `public-runs-v3` |
| 运行日志 | `decision_taken`、`decision_candidate`、`decision_refused`、`operational_rates`（events/decisions/chosen/unknown/refusals/sends/fills） |
| WAL 留存记录 | `core_checkpoint`：`public_learner_through`、`control_learner_through`、`archive_through`、`first_retained_sequence`、`retained_sealed_segments`、`wal_budget_used_bytes` |

### 订单与命令证据

实时私有回报和历史回补共用每批成交身份暂存。连接器与 Core 从规范帧和应用前订单代际派生同一组私有成交及终态。Core 核对实时与回补类型、成交身份、数量、价格、费用以及终态，载荷不符时保留权威账务并停用模型。私有终态与撤单式改单回报通过 Core 的订单索引查找已尝试且仍未决的命令。检查点恢复从权威命令表重建未结命令索引。终态记录使用共享有序映射，只有代际、累计量与账本未能核清的终态仍算未结义务。

### 重复计算与部署复核

- 经营报告在可用的早期检查点之后读取连续 Core WAL，也可指定独立档案，从创世段沿同一个读取器核验至保留段。设置经营起点的实例自动保留 Core 原始归档。离线交接在持有 Core 写者锁时复制和认证原始前缀。目标机交接与长期稳态回收仍为 NotVerified。
- WAL 归档按两个 Learner 报告的水位限制，从最旧合格段开始迁移。事故配额诊断与写入器共用活动目录统计；已封口事故可归档。目标机须核对中断恢复、提前封口、配额回收和文件系统总占用。
- Shadow 逐次决策写入有界异步运行日志，观察窗口单独报告日志丢弃。目标机仍需核对日志轮转、诊断过大和决策耗时分位。
- 控制 Learner 的市场样本水库、状态空间大小、求解轮数与耗时、发布年龄和内存在目标机待测。
- 控制 Learner 通过已验证批次书签恢复私有学习，并保留有界的执行样本。约化转移按市场格复用，分箱、执行参数或该格输入改变时重新计算。增量矩阵求解和长期归档回收仍待接入。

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

## 2026-11-28 Profit-First 收敛审计

本次按 Profit-First Market Maker 方案复核当前源码。文档目标已收敛为真实自融资净经营财富，成交量只作诊断和同分排序。当前源码尚未完全达到该合同。

| 检查项 | 当前实现 | 判断 |
|---|---|---|
| 净利润主目标 | `control/reward.rs` 现在按 `profit - risk - resources` 评分，旧 `profit` 字段仅为序列化兼容字段，Learner 更新时强制归零 | 代码已修复。授权中的旧利润权重调节参数仍保留为兼容输入，后续格式切换时可删除 |
| 联合经济评价 | `ValueVector` 已保留利润、运行风险和资源分量，`conditional_mixture` 已支持条件分支区间合成 | 部分完成。需要确认手续费、Fill-Markout 联合矩和库存续值是否在同一动作终点比较 |
| 执行后验 | `ExecutionBelief`、命令代际、部分成交和未决命令已进入 Core 状态 | 部分完成。撤单生效竞态、服务比例和前瞻覆盖仍标记 NotVerified |
| 参考市场 | BTCUSDT BBO 在设计中允许作为只读协变量 | 未实现。当前文档和状态均标记为可选未接线 |
| 续值求解 | 当前 Learner 仍发布平均收益、相对值、终端修正和约束影子价格相关字段 | 部分完成。有限期合同已从生产设计降为局部终端修正近似，但代码仍保留约束影子价格驱动的风险/资源路径 |
| 固定 TTL | 源码仍存在健康 TTL、策略复核期限和保护超时 | 需要区分。健康与命令保护时限属于执行安全，不能当作策略固定 TTL。策略撤留应由剩余价值比较触发 |
| 风险资格 | `model_risk_valid` 与独立 `operating_stress` 资格仍由快照和发送前复验控制 | 保留。真实账户风险事实和目标机证据尚未验证，不应强制改为 true |
| 真实盈利证据 | `operating-report` 能报告净利润、Funding、Maker 成交和净 Edge | 未验证。当前只有 Shadow 和源码检查，不能据此声称真实盈利 |

当前评分路径已移除利润权重调节的影响。旧利润权重调节字段已删除，旧格式快照必须重新发布。

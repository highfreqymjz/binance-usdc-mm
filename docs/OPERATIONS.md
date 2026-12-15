# 实时运行、保护与恢复

系统清理和迁移边界见[迁移清单](SYSTEM_INVARIANTS.md#5-迁移与交接)。本文件只规定运行、保护和恢复操作。

值班以[最终设计](FINAL_SYSTEM_DESIGN.md)、[同版验收](IMPLEMENTATION_STATUS.md#生产流水线与证据分级)和已安装发布为准。恢复及历史账务依赖的 WAL 按实际水位保存。

**价值发布切换。** State 238、Model 74、Snapshot 145、公开候选 38、在线统计 15，学习检查点 v45，内部 schema 26。状态、模型、控制快照、在线统计或学习检查点格式不同时，已有实例在停机前拒绝切换。保留原 WAL、学习证据、归档和所有账务责任。不能用新程序直接接管旧格式，也不能通过清空目录或重建账本重置授权。已有实例的跨格式迁移不属于同版切换。升级前须由原程序核验链头、结清订单与未决责任并完成核账，另行处理历史及授权承接。状态检查点格式或版本不符、读取不可用时停止恢复，不跳过该文件改读更旧的检查点。同版损坏恢复仍须验证日志链并重建至已提交头。

**配置格式。** 当前版本需要显式提供 WAL 尾部策略和分段大小、执行模式、启动额度读数、节流参数及完整日志配置。首次安装使用同版 `mm-mkconfig.py`。已有实例缺字段时拒绝加载，保留原账本、授权和未结责任。学习检查点只接受 v45（内部 schema 26）。旧触价累计表没有观测顺序，不能推断滚动窗口的到期次序。恢复时逐条核验窗口并重建频数索引。已发布处置深度的非零概率索引从模型实测分布重建，不单独持久化。

**执行调度配置。** 首次安装由发布包的 [live.json](../deploy/live.json) 和交易所读数生成配置。已有实例使用 `mm-deploy.sh update`。部署脚本在停机前用目标版本的 `validate-execution` 离线校验候选配置，记录原文件与候选文件的 SHA-256。切换前复核原文件，切换后由同版脚本再次核验两份摘要。需要修改时，仅在 Trader 和 Watchdog 均停止后原子替换。旧配置若完全没有 `execution.scheduling`，部署脚本从已核验的发布策略导入整段。已有该段则保留仍有效的实例值，删除已退役字段。旧七字段调度配置按完整字段集识别，从发布策略补齐恢复次数、退避及看门狗记录上限。其他不完整配置、未知字段或摘要改变都会中止。配置转换不访问交易所，不改账户、授权、历史起点或 WAL。

| 字段 | 用途 |
| --- | --- |
| `decision_ms`、`delivery_margin_ms` | 从准入期限中预留决策、持久化及交付时间 |
| `maximum_unconverged_cycles`、`maximum_recovery_backoff_ms` | 账户快照持续不一致时的停机阈值和退避上限 |
| `watchdog_maximum_source_records` | 接管时允许读取的源日志记录上限 |

部署脚本自动删除旧版的批量、等待、状态刷新、窗口提前量、续期重试和看门狗轮询字段。行情按连接数、心跳期限和实际帧耗时分配读取时间，主循环按剩余交付时间和本轮记录耗时让出。请求窗口覆盖准入期限，续期服从交易所冷却和计费窗口。看门狗按预检与租约期限唤醒。状态文件与运行日志共用发布周期。状态套接字只接受同版客户端发送的标准请求帧。

**升级时的接口变化。** 启动器传递本次核验的配置长度。直接运行命令时，在子命令前按输入类型传入 `--maximum-bytes`，网络或本地套接字还需 `--timeout-ms`。配置文件使用核验时的字节数，WAL 使用实例的 `maximum_record_bytes`。查询交易所须提供 `--state-dir`，监视须提供 `--interval-ms`。控制命令须提供 `--input`，只接受 Trip 或 TripReduce。读取状态用 `status`。状态计算失败时文件和套接字都报告错误，不能把错误当作空仓证明。

**恢复起点。** 启动、看门狗预检和应急复制只选最新 Core 检查点。文件名序号、内容、校验和或日志衔接失败时拒绝继续，原文件保留供核查。目录没有检查点时才从完整日志开头恢复。学习重建若需要覆盖最早的保留历史，选择目标切面之前或恰好在该切面的最早保留检查点。交还后物理位置变化仍需校验同一条链。观察记录在每轮结束时提交，尚未持久化的累计字节达到单条记录预算时提前同步。应急副本通过链头校验并持久化后才发布。

**停机。** 带仓停机期间继续减仓和核账，外层停止期限由服务管理器执行。手工直接运行时没有该外层停止期限，核账无法完成时进程可能持续等待。无仓位时仍按核账周期限制等待。

**启动与预热。** 核对构建与授权、账户模式、费率、持仓、活动订单及在途命令。桥接深度快照并核验私有回报覆盖。在同一切面恢复 Core 和 Trader 学习状态。事实缺口限制相关动作，独立保护及核账继续运行。

**报价。** 普通 Maker 在合法域内比较 Wait、Keep、Post、Cancel 与 Amend，并按实际余量与订单代际生成差量。同一已发布适用域 H 内读取含队列/在途状态的累计现金矩价值；H 不是 TTL，工作订单机会和未决责任随实际事件复核保留。最新接管进度见[实现状态](IMPLEMENTATION_STATUS.md)。

Trader 消费 Core 已提交的唯一事件增量。后台使用不可变切面拟合和求解，事件侧按身份、授权、适用域与水位安装完整结果。运行中核对模型/控制版本、状态年龄及 writer/driver gap。

**恢复与核账。** 原子提交当前账户/订单状态、去重水位与未决命令索引。发单前持久化唯一意图和命令身份。重启获取新租约并隔离旧发送者，逐个向交易所查询未决订单，按真实成交身份核销。针对断流窗口查询成交及费用，按去重身份补记缺失事实。请求结果不明时保持 UNKNOWN 并占资，禁止盲目重发。快照损坏或账户无法对齐时冻结增险，保留撤单与核账，报告未结义务。当前格式 WAL 和检查点共同恢复已提交事实及未结义务。

**持续经营与停止。** 系统持续运行，没有经营或处置截止日期；H、T、T_g 是每个价值发布内部的滚动视界，到期只触发重建。模型超出自身证据覆盖时暂停新增风险（WAITING），新模型安装后恢复。主动停止（`mm-deploy.sh stop`）时撤除全部普通订单，用 reduce-only 将库存减至零，核账后退出；无法清仓时进程按单元超时结束，Watchdog 继续保护。保护触发与不可恢复故障同样停止新增风险，并保留未结责任。

[部署与运维入口](../deploy/README.md) · [首次连接](#首次连接) · [验收](IMPLEMENTATION_STATUS.md#生产流水线与证据分级)

**主动减仓。** 记录触发原因、被动基准、预估深度成本、费用、价格边界和可能库存。生效前后均核对在途命令。部分成交或拒单后按真实余仓重新评价，未确认时继续占用减仓额度。模型不可用或保证金危险时立即冻结增险、撤单并核账；紧急主动处置仍须符合已授权的范围、可核验盘口和单向减仓条件。

学习参数、记忆、未成熟标签及已消费水位一并核验；检查点后只消费必要恢复后缀。未知回报按持久命令身份查询。

在有界 Runlog 中查看 `category=fault`，用 `wal_seq` 关联权威事实、保护动作和恢复结果。Runlog 启动失败或事故诊断不完整时查看服务 stderr 和已配置告警端的 `incident_diagnostics`。交易保护仍由权威持久化、磁盘预算、核账和独立 watchdog 决定。停机和恢复时继续核对待入账成交、终态与在途命令，订单终态须和权威账本一致后才计为已结清。WAL 留存只由 Core 检查点决定：`core_checkpoint` 记录 `reclaim_through`、`first_retained_sequence`、`retained_sealed_segments` 和 `wal_budget_used_bytes`。见[故障记录](../deploy/README.md#故障记录)。

公共覆盖缺口使依赖该流的特征失效。核对序列桥接、恢复切面、记忆遗漏误差及其来源，并区分合法等待、模型缺口与处理阻塞。

执行律消费实际 Attempt、ACK、拒绝、生效、成交和终态。私有曝光及同一终点的数量与价格反馈进入候选评分。

决策日志记录输入及模型版本、基准、候选、动作差下界、覆盖及最新切面复验。分别记录 `positive_economic_advantage`、`ranking_unproven`、`search_incomplete`、`model_unidentified`、`numerical_unresolved`、`no_positive_edge`，另报事实失效、非法、在途和实际发送失败。快照安装、接受请求、确认在簿和实际成交分开计数。

**背压与过载。** 核对输入速率、峰值积压、最老观测、后台时长、持久回执、续租余量和保护发送尾延迟。背景计算按版本合并，真实事实按序消费。CPU 调度延迟与内存不足分别诊断。

**持续校准监控。** 记录预热阶段、公共/自身证据覆盖、模型与快照身份、已完成证据窗口与乘子、发布年龄及逐动作拒绝原因。快照过期或模型失效时停止新增普通经济报价，仍按当前账户、订单义务、交易所规则、资金授权及独立保护判断已有挂单是否需撤销。账务、独立保护与死手开关按各自条件继续运行。

## 最快相容 Binance 执行与接管
普通 Post/Amend/Cancel（含普通经营退出时同类撤单）唯一生产执行通道迁移为长连接 USDⓈ-M ws-fapi：wss://ws-fapi.binance.com/ws-fapi/v1，order.place/order.modify/order.cancel，保持 LIMIT GTX、精确数量价格、真实 clientOrderId/modifyId（按端点支持）、durable Attempt-before-send、同一 Core 订单代际和授权。采用已有获授权密钥的官方签名；已有 Ed25519 则优先 session.logon，逐命令 timestamp/recvWindow 等必需字段仍保留；不要求新密钥，不自行变更权限。支持连接 epoch+request ID 到 attempt 的唯一关联、多请求在途/乱序、私有事实先于 ACK、拒绝/限额/未知状态分型、24h 轮换/心跳/鉴权撤销；新旧连接只有一个发送所有者，已发未决命令保留，先按身份查证而非 REST 重发。禁止普通命令自动 REST fallback 或双写。保护/Watchdog 独立可用的现有授权路径保留，不因交易 WS 故障失效。逐个审计 Binance REST 调用：实时事实优先订阅流，支持且语义等价的频繁查询优先同类 WS API（order.status、position/account/balance、book snapshot、time 等逐项核实官方方法与实际性能）；REST 仅保留无等价 WS 的规则、历史账务、核账、初始化/恢复必要资源及独立保护，不为消灭 REST 牺牲证据、权限或可靠性。UID ORDERS 共用，IP REQUEST_WEIGHT 按当前官方不同池及单/批订单重叠规则独立计账，禁止重复额度；保留实际 rateLimits 证据。若官方专用低延迟端点（如 ws-fapi-mm）有合法账户资格，仅经文档/权限核实和同口径实测后选择，不默认可用、不申请或绕过资格。
公共行情：单合约实时 bookTicker（/public），最快正式支持且可桥接的 diff depth（当前公开 100ms）及 /market aggTrade、markPrice，私有 listenKey 流优先 TRADE_LITE 早期成交证据、ORDER_TRADE_UPDATE/ACCOUNT_UPDATE 补全订单/费用/账务。raw trade 仅当官方稳定支持该合约、身份/方向/时间/普通成交与 RPI 区分、缺口恢复及实测优势均核验后接管相应消费者；否则保留 aggTrade.nq，不将 q 或未知普通量当 FIFO 服务。两个流共存必须按原生 ID/区间统一归属、去重、晚到补证，不重复 Hawkes 计数、队列服务或价格标记，不跨不同 epoch 伪造全序，不把聚合接收时刻当撮合时刻；历史统计按流/聚合语义和执行协议身份隔离，重用有依据的父层不直接迁移 REST 延迟或减固定毫秒数。BBO 不等完整 L2；保持快盘口和深度桥接、缺口覆盖及恢复。无需独立 recorder 或研究任务。用户只读 RTT 数据（100次/方法）：ping WS/REST p50 0.79/2.28ms，time 0.81/2.22，ticker.book 1.06/1.97；不是订单单程或生效延迟。报告接收/提交/排队/决策/WAL/发送/ACK/可辨 effect/私有回报时间，分开本地与交易所时钟，禁止伪造 effect；目标机验收与授权后真实命令校准分开，不发试探单。官方依据：https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/websocket-api-general-info ，https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-api/trade ，https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-streams/public ，https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-streams/market 。
部署前检查普通交易无 REST 发送消费者、WS 连接/鉴权/心跳/轮换与未决核账；测试只读及确定性协议 fixture，真实命令需另获授权。记录实际端点/操作、权重池、选择原因及替代/保留 REST 列表。

### Binance REST 逐端点审计（查阅日期 2026-12-09）

范围：`crates/exchange-connectors` 中全部 Binance USDⓈ-M REST 调用（`rest.rs` 的 `Query`、`service.rs` 保护写、`execution.rs` 保护撤单/处置单、`stream.rs` 深度快照与 listenKey、`clock_check.rs`、`binance_history.rs`）。权重为官方文档值（REST 见 `binance_request_load.rs` 顶部所列 REST 页面；WS 见下列页面），均未经实盘核验；运行时以每个应答的 `X-MBX-USED-WEIGHT-*` / `rateLimits` 记账。频率在加载时推导（`daemon::derive_recovery_cadence`），不再配置：轻刷新周期 = `health_ttl_ms − 2×maximum_cycle_ms − ping − 2×maximum_admission_ms − 1`（生成配置下约 2009 ms）；完整核账在上次干净核账后 `full_valid_ms − health_ttl_ms` 到期，账户事件/差异/失败提前触发；完整核账最短间隔为使全部请求维度保留常备余量的最短周期（二分求得）；佣金费率按 `full_valid_ms` 证据有效期重读；时钟按每次往返校准的证据有效期重测（`clock_check::calibrate`）；listenKey 续期 30 分钟，deadman 续期按 `safety_policy.renewal_interval_ms`。

规则（最终设计“Binance 连接”节）：实时事实优先订阅流；有语义等价 WS API 方法的频繁查询优先 WS API；REST 只保留无等价 WS 的规则、历史账务、核账、初始化/恢复必要资源和独立保护；不为消灭 REST 牺牲证据、权限或可靠性。WS API 与 REST 的 IP 权重是两个池（REST 单/批下单、改单、撤单同时计入 WS 池），ORDERS 按 UID 共用。

WS API 方法清单（USDⓈ-M，`wss://ws-fapi.binance.com/ws-fapi/v1`）：`order.place`/`order.modify`/`order.cancel`/`order.status`、`algoOrder.place`/`algoOrder.cancel`、`account.status`/`v2/account.status`、`account.balance`/`v2/account.balance`、`account.position`/`v2/account.position`、`depth`、`ticker.book`、`ticker.price`、`userDataStream.start/ping/stop`、`session.logon/status/logout`。文档没有 `time`、`ping`、`exchangeInfo`、`openOrders`、`accountConfig`、`symbolConfig`、`commissionRate`、`premiumIndex`、历史成交/订单/收入、`countdownCancelAll` 或批量撤单的 WS 方法。

| REST 端点（权重） | 用途 | 频率 | WS 等价（权重） | 决定与理由 |
|---|---|---|---|---|
| `GET /fapi/v3/account`（5） | 轻刷新账户快照：钱包、权益、可用保证金、外部仓位检查 | 每 2 s（轻刷新）；完整核账前后各 1 次 | `v2/account.status`（5，WS 池）：字段同 V3（按代码实际读取的字段逐项核对的结论，不是官方声明）（顶层合计、`assets` 含 `walletBalance`/`marginBalance`/`availableBalance`、`positions` 含 `symbol`/`positionSide`/`positionAmt`） | **轻刷新迁移到 WS**：频繁且语义等价。走普通命令连接 `CommandIo`，`Kind::WsAccountRead` 经 Core 预算准入（`ws_account_read`=WS 池 5，`validate_capability_costs` 校验下限），授权围栏与记账窗口检查同 `order.status` 查证；应答 `result` 作为证据体入 WAL，`rateLimits` 记到 WS 池。普通轻刷新在命令连接不可用时不改走 REST，不续期，已发送的请求仍按原通道结算。应急保护独立使用 REST。完整核账保持 REST，不依赖交易连接。 |
| `GET /fapi/v3/positionRisk`（5，带 symbol） | 轻刷新仓位、持仓模式核验 | 同上 | `v2/account.position`（5）：字段同 V3（按代码实际读取的字段逐项核对的结论，不是官方声明） positionRisk，同样只返回有仓位或挂单的合约 | **同上迁移**（带同一 `symbol`）。 |
| `GET /fapi/v1/openOrders`（1，带 symbol） | 轻刷新/完整核账的挂单快照 | 每 2 s + 完整核账 | 无（WS 只有按单 `order.status`） | 保留：无等价方法；实时订单事实来自 `ORDER_TRADE_UPDATE`。 |
| `GET /fapi/v1/openAlgoOrders`（1） | 外部条件单核验 | 每 2 s + 完整核账 | 无 | 保留：无等价方法。 |
| `GET /fapi/v1/accountConfig`（5） | 单资产/单向模式与交易权限 | 每 2 s + 完整核账 | 无（`account.status` 有 `canTrade`/`multiAssetsMargin`，但无 `dualSidePosition`，`v2` 都没有） | 保留：无语义等价方法，不拼凑证据。 |
| `GET /fapi/v1/symbolConfig`（5） | 逐仓、杠杆、自动追加保证金 | 每 2 s + 完整核账 | 无（`account.position` 有 `marginType`/`isAutoAddMargin`/`leverage`，但这是另一组仓位快照，模式证明依赖 symbolConfig 的独立来源） | 保留。 |
| `GET /fapi/v1/apiTradingStatus`（10；带 symbol 为 1） | 量化交易限制 | 每 2 s + 完整核账 | 无 | 保留。 |
| `GET /fapi/v1/premiumIndex`（1，带 symbol） | 核账估值用的标记价格 | 每 2 s + 完整核账 | 无 WS API 方法；实时标记价来自 `markPrice` 订阅流 | 保留：与账户读同一切面的核账证据，与行情流独立。 |
| `GET /fapi/v1/exchangeInfo`（1） | 合约规则与 `rateLimits` | 启动、规则到期的完整核账、生成配置 | 无 | 保留：规则/限额权威来源。 |
| `GET /fapi/v1/time`（1） | 服务器时钟证明 | 启动，之后每 300 s（失败后 2 s 重试） | USDⓈ-M WS API 文档无 `time` | 保留。 |
| `GET /fapi/v1/depth`（limit=1000，20） | 深度快照，diff depth 桥接 | 行情流启动及缺口恢复 | `depth`（limit=1000 同为 20） | 保留：初始化/恢复资源，频率按缺口；行情恢复不依赖带签名会话的交易连接，WS 无权重节省。 |
| `GET /fapi/v1/order`（1） | 完整核账按 clientOrderId 补查窗口前订单；保护预算中的逐单查询 | 完整核账中按需 | `order.status`（1） | 保留：恢复/核账必须在交易连接不可用时可用。未知普通命令的身份查证已走 WS `order.status`（#829）。 |
| `GET /fapi/v1/commissionRate`（20） | 费率 | 完整核账中每 300 s 至多 1 次 | 无 | 保留。 |
| `GET /fapi/v1/leverageBracket`（1） | 维持保证金分档 | 完整核账 | 无 | 保留。 |
| `GET /fapi/v1/rateLimit/order`（1） | 账户 ORDERS 限额 | 完整核账 | 无 | 保留。 |
| `GET /fapi/v1/fundingInfo`（1）、`GET /fapi/v1/fundingRate`（1–20） | 资金费参数与历史 | 完整核账 | 无 | 保留：历史账务。 |
| `GET /fapi/v1/allOrders`（5）、`GET /fapi/v1/userTrades`（5）、`GET /fapi/v1/income`（30） | 断流窗口的订单、成交、收入核账 | 完整核账（≥60 s 一次） | 无 | 保留：历史账务与核账。 |
| `POST`/`PUT /fapi/v1/listenKey`（1） | 私有流创建与续期 | 创建或续期请求起点加上扣除实测建连和静默检测耗时后剩余有效期的一半 | `userDataStream.start`/`ping` | 保留：低频；私有流生命周期不绑定交易连接。 |
| `POST /fapi/v1/countdownCancelAll`（10） | deadman 续期 | 每个续期间隔 | 无 | 保留：独立保护。 |
| `DELETE /fapi/v1/allOpenOrders`（1）、`DELETE /fapi/v1/algoOpenOrders`（1） | 停止时清扫 | 停止/保护 | 无 | 保留：独立保护。 |
| `DELETE /fapi/v1/order`（1，另计 WS 池 1）、`POST /fapi/v1/order` reduceOnly（ORDERS 1） | 保护撤单、处置减仓 | 保护/处置时 | `order.cancel`/`order.place` | 保留：独立保护路径，交易 WS 故障时仍须可用；普通 Post/Amend/Cancel 已只走 ws-fapi。 |
| `main.rs query …`、`mm-mkconfig.py` 证据读取 | 运维/生成配置的一次性只读 | 人工 | — | 保留：非运行期。 |

`order.modify` 的 `modifyId`：官方 Modify-Order 页（WS 与参数表）列出可选参数 `modifyId`（INT64，“User-defined modification identifier, returned as-is”，不校验唯一性），故普通改单继续发送 `modifyId`=命令 id。

首次配置从发布策略的 `command_key` 明确选择 `hmac` 或 `ed25519`，不自动切换密钥类型。选用 Ed25519 时，每条命令连接先执行 `session.logon`，之后命令保留 `timestamp` 和 `recvWindow`，省去逐条签名。

文档 URL（2026-12-09 查阅）：
- 通用信息、限额池、`session.logon`：https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-api-general-info
- `v2/account.status`、`account.status`、`account.balance`：https://developers.binance.com/docs/derivatives/usds-margined-futures/account/websocket-api/Account-Information-V2 ，https://developers.binance.com/docs/derivatives/usds-margined-futures/account/websocket-api
- `v2/account.position`、`account.position`、`order.*`、`algoOrder.*`：https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/websocket-api/Position-Info-V2 ，https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/websocket-api/Modify-Order
- `depth`、`ticker.book`、`ticker.price`：https://developers.binance.com/docs/derivatives/usds-margined-futures/market-data/websocket-api
- WS API 目录（含 user-data-streams）：https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-api

## 连续做市运行与放行

放行按 [实施与验收](IMPLEMENTATION_STATUS.md)；不设独立统计或容量前置任务。实际数据、经济与资源测量复用生产消费者和已授权事实；不启动额外 Real、探测写权限或恢复回测/Shadow。普通经营放行仍以第一阶段资格与明确批准为准，不以历史私有样本数作为发送门。

普通服务必须使用最新已批准版本的累计现金矩价值发布；源码/数学与现场验收分别记录。运行期间每个相关事件触发当前经济重估，已有订单与空侧补单优先，不等待后台价值发布求解或扩覆盖；部分成交重估余单而非自动撤销。参数/参考快照只在实际依赖适用时复用，不能靠延长 freshness 掩盖失效。前台权威事实、租约、保护和发送持久屏障不让位于学习/求解。

值班按 [数学及高频验收](HFT_VOLUME.md) 记录真实事件与决策频率、计算分段、发送生效界、双侧确认在簿时间、全部空档原因、fill-to-refill、单位净收益及周转。同工作量与可估覆盖下持续降低端到端延迟。长期正机会却无法补单属于性能失败。实际账户费用、Funding 和未结责任均入账。

运行窗口中的 `valuations_per_second_milli` 为已应用决策中完成估值的非 Keep 候选数乘 1000 后除以窗口秒数。一对报价按一项候选计。窗口时长为零时无速率。

`latency_decision_cut_to_diff` 从提交快照计至工作线程生成决策记录，包含排队，截止于日志编码之前。只统计已应用的 Keep 和选中候选。按 cut_to_diff_samples 和窗口分位数比较，零样本不报告耗时。缺时钟的有效决策单列于 `cut_to_diff_missing`。另查拒绝、被取代和 Unknown 计数，有效决策的延迟分布不代表全部请求成功率。编码完成、发出和回报另计。

读数位置（只读，不是策略门）：运行日志 `operating_window` 与状态快照 `window/run`。有结构化来源的空档按最终规范 §6.3 汇总为 `{ask,bid}_r4_{no_positive_b,illegal,condition_missing,value_not_applicable,numerically_unresolved,compute_budget,pending_obligation,protection}_ns`；原因只有自由文本或随遗漏截断丢失的（`decision_unknown`、`candidate_refused`、`no_candidate`、`no_review_due` 及无原因时段）计入 `_r4_unattributed_ns`，不猜测归类；各类之和等于 `{side}_empty_ns`。该侧保留的遗漏中有 `UnvaluedModel`（缺适用律或价值）时记 `{side}_gap_condition_missing_ns` 并计入条件缺失；同侧另有已估值但无正 B 的价位时以无正 B 为主原因、条件缺失为并发原因；决策最多保留 4 条遗漏，故此项为下界。「数值未分辨」按侧计时：select 在决策只保留选中计划之前，按侧记下是否有该侧 Post 的计划符号未分辨（Â+ε>0≥Â−ε，`LiveStatus::numerical_unresolved_posts`，[卖, 买]）；该侧保持基准时它先于「无正 B」成为主原因（`{side}_gap_numerically_unresolved_ns`，归入 `_r4_numerically_unresolved_ns`）；同一侧同时有条件缺失（`UnvaluedModel` 遗漏）和未分辨的 Post 时，主原因也记为「数值未分辨」，条件缺失作为并发原因计入 `{side}_with_condition_missing_ns`。「模型未识别」仍是整个决策的标签，只按决策计数；它按侧的部分是上面的条件缺失（`UnvaluedModel` 遗漏）。有正 B 的覆盖按时间计，两组读数：`positive_b_ns`÷`authorized_ns`（及 `positive_b_observable_ns`÷`observable_authorized_ns`，分母为行情与账户事实均可用的授权时间）只计「上一次决策选中正 B 命令」到下一次决策之间的时间，挂单在簿而决策选 Keep 时不计，稳态下接近 0；`valued_quote_ns`÷`authorized_ns`（及 `valued_quote_observable_ns`）计「至少一侧订单在簿，且上一次已估值决策选了正 B 或保持现任」的时间，这才是模型选择并保持报价的覆盖。门控关闭（停机、deadman、断流等）期间两者都不计。决策计数：`decisions_positive_b`、`decisions_positive_b_proven`、`decisions_ranking_unproven`、`decisions_search_incomplete`、`decisions_model_unidentified`、`decisions_numerically_unresolved`、`decisions_no_positive_edge`、`decisions_without_live_status`。延迟分段（含排队）见 `segments` 的 `latency_*`：`latency_decision_cut_to_proposal`、`latency_ingress_to_applied_decision`、`latency_attempt_to_durable`、`latency_attempt_to_send`、`latency_send_to_ack_ws`（普通命令经 ws-fapi 的往返）、`latency_send_to_ack_rest`（保护撤单与处置单经 REST 的往返）、`latency_refill_to_send` 等。后台发布在 Trader 线程上的耗时见 `model_lifecycle.json` 的 `timings`（读报告、安装/切换含 WAL 记账、市场记忆重建，最近值与最大值）；求解本身的墙钟/CPU 见 `learning.background.kinds.control_solve`。

**线程放置（`learning.background.placement`）。** 调度由操作系统完成，不另设调度器。Trader 启动时只读一次目标机：允许的 CPU（`sched_getaffinity`，已含 cpuset/taskset）、`/sys/devices/system/cpu/cpuN/topology` 的物理核与 SMT 兄弟、`/proc/interrupts` 的逐 CPU 中断数。允许集中有至少两个完整物理核时，事件线程绑到中断最少的物理核（同数取 CPU 号最小者）的第一个硬件线程，其 SMT 兄弟空置，其余线程（网络、命令、写者、学习）在剩余 CPU 上运行，后台仍为 nice 19 或 idle 类；不足两个完整物理核或拓扑不可读时不绑核。源码不指定任何 CPU 号；`reason` 为 `EventCoreReserved`/`TooFewPhysicalCores`/`TopologyUnreadable`/`PinRefused`/`Unsupported`。如需改变放置，由运维用 cpuset/taskset 改变允许集，而不是改源码。

主机 CPU 积分/steal、内存及磁盘分别核验；有界后台合并任务，停止非必要 profiler/日志，不能持续耗尽额度。仅在维护者批准且完成源码/数学合同后进行现场；禁止为取证强制发送。保留已有保护授权和独立 Watchdog。


## 交易限制恢复

按账户、适用合约和限制类型记录最近的权威锁定证据、查询范围与提交水位。重启或发送者交接时，恢复尚未解除的限制。`plannedRecoverTime` 用于安排复查；恢复请求须有较锁定证据更新、覆盖同一作用域且按接口语义足以证明限制已解除的认证结果。范围不全、超时或无法解释的缺项保留待核状态。合约解锁后还要核对适用的账户级限制。重新核账未决命令、订单、额度和授权，通过已有发送围栏后，才恢复受影响的动作。保护与撤单逐项遵守交易所当前允许的命令。验收覆盖锁定后重启、预计时间已过仍锁定、仅合约解锁及全部适用限制解除四种情形。

## 首次连接

### 0. 身份与环境

- [ ] 主机、网络出口/区域、账户资格符合 Binance 适用规定；451/403 等拒绝必须锁定，不通过代理/换域名规避。
- [ ] 记录本次 commit/binary hash、主机时钟、CPU/ABI、访问范围（public/read-only/authorized Real）、symbol、开始/结束时间。
- [ ] 公开检查阶段不设置交易凭据；所有输出脱敏，绝不保留 API secret、签名 URL 或私有 listenKey。
- [ ] 所有 REST 的响应与实际时间附 raw hash、来源、单位、接口版本、成功/缺失及有效性，不用文档样例替代真实响应。

### 1. 公开市场事实（无需账户密钥）

```sh
cargo build --locked --release -p exchange-connectors
BIN=target/release/exchange-connectors
MAX_BYTES=$(python3 -c 'import json; print(json.load(open("deploy/live.json"))["maximum_record_bytes"])')
TIMEOUT_MS=$(python3 -c 'import json; print(json.load(open("deploy/live.json"))["maximum_cycle_ms"])')
$BIN --venue binance --environment live --symbol "$SYMBOL" --maximum-bytes "$MAX_BYTES" --timeout-ms "$TIMEOUT_MS" query server-time --state-dir /tmp/mm-check
$BIN --venue binance --environment live --symbol "$SYMBOL" --maximum-bytes "$MAX_BYTES" --timeout-ms "$TIMEOUT_MS" query instruments --state-dir /tmp/mm-check
$BIN --venue binance --environment live --symbol "$SYMBOL" --maximum-bytes "$MAX_BYTES" --timeout-ms "$TIMEOUT_MS" query book --state-dir /tmp/mm-check
$BIN --venue binance --environment live --symbol "$SYMBOL" --maximum-bytes "$MAX_BYTES" --timeout-ms "$TIMEOUT_MS" query mark --state-dir /tmp/mm-check
```

对实际输出逐项记录：

- [ ] `exchangeInfo` 恰好识别目标 `TRADING/PERPETUAL` 以 USDT 或 USDC 报价且同币种结算的线性永续，`PRICE_FILTER`、`LOT_SIZE`、`MIN_NOTIONAL`、支持的订单类型/TIF/价格限制/订单数和请求窗口都从**实际响应**读取；如果字段缺失，则阻断依赖该字段的动作。
- [ ] `serverTime` 与本机收发边界能够约束时钟偏差，交易所毫秒精度不当作精确单向网络延迟。
- [ ] 快照 `lastUpdateId` 与 depth 增量序列、`pu`、epoch 桥接严格连续；缺口使 Book 失效而不是静默接下去。BBO 来自有效订单簿，bookTicker 不覆盖缺口。
- [ ] `aggTrade` 与 `markPrice` 确实收到目标数据类型，记录连接来源和时间；不能因为订阅成功就声称后续标记完整。ordinary/RPI 相关数量字段保留正确语义。
- [ ] mark、index、reference、Funding 指标分别保存，资金费时间字段不解释为成交时间。
- [ ] 记录本机 `t_receive` 和解析/Book/观测时间差、连续数据的 P50/P95/P99/P99.9、缺口和覆盖。当前目标值属于工程目标，不是本次实测。
- [ ] 本次只读可用不表示自有 queue/fill、Cancel/ACK、账户费率、资金规模、盈利已验证。

### 2. 只读账户事实（必须另获合法账户读取授权）

- [ ] `commissionRate` 实际 `makerCommissionRate/takerCommissionRate`，记录获取及有效期；按实际有符号 Maker/Taker 费率计算净权益，并核对经营授权。不能假定历史宣传、测试夹具或静态配置费率。
- [ ] 账户 One-way、Single-Asset、Isolated、Auto-Add-Margin、杠杆和实际 bracket；与风险委托/交易能力合同一致。
- [ ] 账户/逐仓余额、实际已持有仓位、Margin、Funding/Income、实际费用资产；不同真实账务字段不能重复叠加。
- [ ] 全部普通、适用 Algo/条件活动订单与历史成交；缺失/分页/私有流延迟保留 Unknown，不能用空响应假定零仓位。
- [ ] 私有流能按当前 Binance 实际协议订阅、续期、接收、恢复；缺口触发新风险关闭和受控对账。
- [ ] 权限、请求预算/IP/账户订单计数/量化规则从真实范围确定；普通请求不得侵占撤单、查询和 dead-man 的保护余量。
- [ ] 无账户写权限时不得探测 `countdownCancelAll`、真实下单、撤单、改单或减仓。只读检查不证明这些写操作可用。
- [ ] 经营无人工到期日。核对授权方向、已有与在途敞口、实际规则、停止时处置与独立保护。新风险仅合法 Post-only Maker。真实停止后只按授权撤销与减仓，残仓仍是责任。
- [ ] 公共 Hawkes 的前瞻评分不能替代自身订单服务比例、激活延迟、成交与终态的实际识别。触价与真实 Fill 分开记录。

- [ ] 实时预热启动和持续在线校准可观察；已持久化的参数、统计、水位及待成熟标签重启后恢复，缺口重新在线识别。记录前瞻评分、公共/自身覆盖、模型与快照身份；不以固定预热时长代替就绪。

### 3. Real 与故障保护独立验收（此处不授权）

用户另行明确批准账户、symbol、动作、资本授权/最大损失、经营授权及明确的可选敞口限制与退出策略后，按本手册实施。主动减仓权限生效后，核验该账户的 reduceOnly、IOC 限价、拒单和部分成交核账。第一阶段确认实际生产反馈消费者能在解析/真实已授权历史观测上正确更新预测（不训练策略、无固定私有样本门）；真实新经营的私有反馈验证属于第二阶段。另确认：交易所 countdownCancelAll 首单前激活、watchdog fenced 接管、主动 Cancel All 及适用条件单核验、私有成交与 UNKNOWN/WAL、实际残仓/费用/退出及安全重启。缺少授权或证据时，保持恢复或保护状态。

watchdog 预检、状态检查和 WAL 分叉使用同一检查点书签读取逻辑。源检查点带有物理书签时，先认证锚定帧，再读取后继帧。预检和分叉的记录上限约束实际读取的记录数。Trader 恢复学习水位时同样认证物理书签，即使当前水位等于书签序号。目标机仍须验证回收旧段后的完整接管和续读。

### 4. 验收记录

每项记录 PASS / FAIL / NotVerified、版本、时间窗、原始证据与未覆盖情况。

## 学习统计的持久化

持久化核对 Core 检查点与同切面的 Trader 学习状态、链哈希、参数与标签水位。重启先认证检查点，然后消费可核对的必要 WAL 后缀。统计缺口按来源与时间段显式标识。丢失恢复证据时保留真实账务、已用额度和在途义务，按账户事实核对。每条成交和迟到费用按身份仅入账一次。

**接管与交还后的学习状态。** Watchdog 分叉应急账本时从主账本最新 Core 检查点 C 之后开始（应急 WAL 首条记录为 C+1，并在分叉头 H 写一份自己的 Core 检查点）；应急进程不学习、不写学习检查点，并按自己的检查点保留数回收应急 WAL。交还把应急账本提升为主 WAL 后，Trader 启动时按以下顺序恢复学习状态，并在生命周期状态的 `learning` 段写明结果：

1. 连续恢复：账本上仍有学习检查点同切面 L 的 Core 检查点或能从更早状态重建至 L，且 L 之后的记录都在。统计从 L 逐条观察到账本头，包括应急期间的成交、撤单、费用与两次 `Restart`。`continued_from = L`，`unobserved` 为空。
2. 带缺口续接：L 之后的记录或 L 处的 Core 状态已不在账本上。统计从 L 的检查点接到账本上最早的、晚于 L 的 Core 检查点 G，再逐条观察到账本头。`unobserved = {after: L, through: G, saved_cut_authenticated, reason}`；必须通过同切面 Core 检查点、WAL 前驱哈希或已验证模型切面认证 L。缺少链证明或发现冲突时拒绝恢复。L+1..G 的记录不进入统计，L 时仍未成熟的标签按重启处理：未到期 markout 记为 unavailable，在途命令、未终结订单曝光、队列代际、未平库存片段和未结束经营窗口均按中断删失，不记零成交、拒单或确认延迟。
3. 仅在学习检查点缺失且没有旧版文件时从保留的 WAL 重建。读盘、验链、重放或观察失败时停止本次恢复。WAL 从第一条记录起完整保留时（新实例、新 WAL）重建含全部历史，不算丢失；WAL 已有回收时 `history_lost` 写明原因，这份统计及其后写出的学习检查点带 `statistics_began_without_history` 标记。此时 `control-learner.json` 的 `execution_law_withheld` 列出统计少于已安装模型执行证据的计数，已安装且切面已验证的模型在原地切换（市场记忆基不变）时沿用其执行律，直到统计不少于它；模型需退役重装或没有已安装模型时，按现有统计在当前切面如实出律。

学习检查点不做跨版本兼容：其他版本的检查点被拒读并停止恢复；四个命令结果计数不落盘，每次成形后由 Core 保留的命令重数。

交还操作须满足（主机脚本不在仓库内，按此核对）：

- 保留实例状态目录下的 `trader-learning-v45.json.gz`，不随旧主 WAL 一起删除或移走。文件缺失时走第 3 种结果。
- 提升应急账本时保留旧主账本的 Core 检查点文件（`core.wal.ckpt*`，与提升后的检查点同名规则、同目录）。应急 WAL 尚未回收分叉前缀时，其首条记录紧接检查点 C，Trader 可用 C 的状态做第 1 种连续恢复；这些旧检查点不被 Core 选作恢复起点（有更新的应急检查点），下一次 Core 检查点完成时按保留数清除。
- 接管后尽早交还。应急进程写满保留数的检查点后会回收更早的 WAL，分叉前缀和应急初期记录随之不可读，只能得到第 2 种结果；缺口内的账务事实仍在 Core 账本和检查点里，只是学习统计无法逐条观察。
- 启动后核对 `learning.continued_from`、`learning.unobserved`、`learning.history_lost` 与 `execution_law_withheld`，并确认随后写出的学习检查点落在当前账本的切面上（Trader 在第 2、3 种结果后会立即请求一次检查点）。

命令结果按 Core 保留的权威身份核对。恢复或重新成形后的首次对账记录已回答 Post、拒单、已回答 Amend、交易所终止及未知/未回答，后续按新事实增量更新。未知/未回答不作为成功或拒绝标签，只有可归属的时间进入时钟与删失估计。`learning.commands` 与 `control-learner.json` 的 `command_reconciliation` 记录切面、计数、状态分布、可用确认时刻样本及队列代际。

冷启动按最终规范 §3–6。先以真实账户和行情建立同一切面的基准和完整候选，条件执行估值供 Diff 读取。不得要求全域表、预热时间、私有样本数或达量。保护与恢复独立，真实责任缺失不得发单。


运行中观察失败不再清空统计：后台线程重读学习检查点，在该检查点是本写者保留的 Core 检查点切面或近期链切面时，从它接到当前账本头，失败记录所在的区间记入 `unobserved`；无法认证时才空起步并写 `history_lost`。

## 运维：五个命令

一个固定实例 `mm`：一个 Trader（`mm-real@mm`）和一个独立 Watchdog（`mm-watchdog@mm`）。运维者只提供 `/etc/mm/mm.env`（`VENUE`、`SYMBOL`、`ENVIRONMENT=live` 与 API 凭据，0600，属主 mm）。没有 policy、授权文件、人工 SHA、截止日期或审批步骤。

| 命令 | 作用 |
|---|---|
| `bash deploy/bin/mm-deploy.sh start HOST` | 首次启动从交易所生成配置（新实例，inception 为当前时刻）；之后的启动恢复同一 WAL 与状态。存在 `emergency/core.wal` 或 `handback.pending` 时执行现有可续交还流程；核实应急 WAL/checkpoint、复制/验证、保留旧账本、旧写入租约到期及新 Trader 核账。失败保留真实责任与保护，不删 WAL。 |
| `bash deploy/bin/mm-deploy.sh stop HOST` | 撤单、reduce-only 清仓至零、核账后停机。仅本次 systemd 调用的可信 receipt、干净且平仓且无接管才停 Watchdog，否则保持保护；已停止/失败且 Watchdog 正在接管的实例按现有 switch/handback 规则处理。 |
| `bash deploy/bin/mm-deploy.sh restart HOST` | stop 后 start。 |
| `bash deploy/bin/mm-deploy.sh status HOST` | 当前发布、服务、内存与最近停机报告。 |
| `bash deploy/bin/mm-deploy.sh update HOST OUT_DIR --toolchain VERSION` | 从干净源码构建、上传并校验，在目标机预装后核对持久格式，并在停机前用目标程序校验已有实例的配置。Core 状态格式不匹配时在停机前退出。模型或快照升级仅在本次停机回执匹配、旧程序严格验链、确认空仓且零挂单零在途、无交还及其他停机责任后才切换。切换后复核同一 WAL 头，锁定并归档已退役的主日志、分段及检查点，最后同步目录。保留账户配置和核账身份。旧格式不交给新程序。相同版本继续原 WAL，拒绝降级。按新程序声明的文件名清理过期学习缓存。 |

人工解除停机统一用 `clear-halt`：`compliance --state-dir DIR --sha256 SHA256` 封存复核过的合规文件；`request-cooldown --config CONFIG --blocked-until-ms MS --note NOTE` 在停机且持有 WAL 写锁时解除匹配的冷却；`operator --config CONFIG --halt REASON --confirm-halt REASON --note NOTE` 仅解除 `external_algo_order` 或 `margin_call`，解除后重新核账。

经营报告按真实账本切口计算：开账为一次运行的首个完整核账切口，关账为停止后首个完整平仓核账切口；任意两切口之间 PnL[a,b]=W_b−W_a−F_external。

```sh
exchange-connectors --venue binance --environment live --symbol "$SYMBOL" \
  --maximum-bytes "$(wc -c < /var/lib/mm/mm/config.json | tr -d ' ')" operating-report --config /var/lib/mm/mm/config.json --checkpoint "$CORE_CHECKPOINT"
```


### 经营成交量证据

上述命令输出的 `execution_volume` 按撮合 UTC 时间汇总。时间窗左闭右开，日键是 UTC 零点纳秒，月键是 YYYYMM。金额字段 `*_atoms` 的小数位见 `money_decimals`，费用 `*_18` 用 10⁻¹⁸ 结算币表示，正值为支出。无撮合时间和关账时刻起的执行单列。费用和成交量已经来自账本，不再加到经营损益。

同一命令可附加 `--volume-evidence FILE.json`。先从报告读取关账锚和账户范围，输入 JSON 对象使用以下字段。

|字段|口径|
|---|---|
|`closing_chain_sha256`、`account`、`instrument`、`currency`、`source`|关账链、账户、合约、结算币、证据来源。必须对应同一切口|
|`as_of_ns`、`week_start_ns`|关账时间、所在周周一 UTC 零点，均为 Unix 纳秒|
|`fx`|按起点排序且不重叠的数组，每段含 `from_ns`、`until_ns`、正整数 `usd_nanos_per_unit` 和 `source`。每单位结算币对应的美元纳元。无证据传空数组|
|`receipts`|可选。按账本 `trade_id` 唯一的数组，每项含 `source`，可附 `native_trade_id`、字符串 `quote_qty`、字符串 `commission` 和 `commission_asset`。佣金和币种成对出现|
|`history_from_ns`、`target_ns`、`remaining_effective_seconds`|可选。外部核对确认完整的历史起点、目标时刻、目标窗口剩余可交易秒数。默认目标为同一账本首次经营开账加 30 日，重新开账不修改期限|
|`official_30d_usd`、`solusdc_market_30d_usd`|可选。同期官方资格金额和市场成交额，单位美元|
|`all`、`excluding_btc_eth`|可选。各含本周 `eligible_maker_usd` 和 `venue_maker_usd`，缺少官方分母时省略该组|
|`application_ns`、`approval_ns`、`grace_start_ns`、`grace_end_ns`、`fee_effective_ns`、`fee_generation`、`first_receipt`|可选。分别记录申请、批准、宽限起止、费率生效及版本和首笔回执标识。生效时刻的成交归新段|

`execution_changes` 按 WAL 序号列出当期首次入账和后续补报。补报的成交额增量为零，手续费只列本次变化。`fx_index` 指向按最终撮合时间匹配的汇率段。交易所两端保证金余额之差扣除外部净流得到 `venue_net_equity_change_18`，与账本经营损益的差额单列。缺一端时留空。

`receipt_checks` 保留票据减账本的差额。异币手续费只保留原值，不作同币比较。目标窗口内的票据成交额有差异时，暂停该窗口的进度推算。缺历史或部分折算时，`maximum_gap_on_known_usd` 只表示按已知金额算出的缺口上界，`missing_evidence` 列明原因。

历史完整性由证据提供者确认。缺少折算或历史覆盖时，已折算部分仍展示，不能据此宣称达标。只有满足覆盖条件时才输出可供 `core.volume_progress` 使用的进度快照，报告不会自动安装。将快照放入经批准的配置后，普通恢复仅在平仓核账时间、WAL 链哈希、累计成交额和合约账户一致时写入 VolumeProgress 事件。全新 WAL 不采纳旧进度。期内重启只能保留已入日志的相同进度，撤下配置或不匹配会清除调度依据。旧读取器可能不识别新事件。调度采用日历秒速率。汇率失效、目标过期或没有剩余缺口时停用量排序。当前安装的费率表单独列在 `closing_fee_schedule`，申请和批准记录不改变实际计费。

### 交接验收与问题定位
当前 #903 修复正常 handback 路径租约等待，#902 允许有已验证 checkpoint 的 retention；不是所有恢复分支已验收。中断/失败重试时应急 WAL 可能增长，必须重新核实 head 与 checkpoint 的连接；所有分支检查旧 writer lease 和唯一发送者。Core/快照格式不兼容时不得归档尚未安全结清的接管责任。无人工删除应急 WAL。具体剩余任务见 #408。

### 持续运行时的容量与日志

- 求解器扩容时先预留整个新缓冲区，成功后归还旧容量。采样期间仍在使用的额度会带入下一次宿主读数。工作区归还额度后，分配器可能仍保留内存，跨轮缓存也可能继续驻留。联合查看进程 RSS、宿主可用内存和求解拒绝原因。不能从单次额度下降推断 RSS 已下降。
- 观察线程落后时，联合查看 `queue_capacity`、`queue_overflows`、`reading_wal`、`backlog_records` 和 `backlog_lag_ns`。队列按记录数限制，单条记录持有的共享状态大小会变化。回放只能读到已持久化的位置，未追平时还要核对 WAL 持久化进度及最近成功写入的学习检查点。资源恢复后会重审待求解请求。恢复中断的公共拟合仍需等接收时间和模型时间都推进，确认此前的同一时刻记录已经收齐。
- 公共拟合窗口按 Core 已记录的单索引预算保留最近的观测。检查 `window_records`、`window_evicted_records` 和 `window_aggressor_events`。拟合或追赶期间用 `deferred_operations` 查看尚待处理的记录数。若 `deferred_lost` 为真，这次拟合无法连续评分，完成时会拒绝采用并记录原因。已有模型仍按原有适用条件使用。

- 运行日志的 `maximum_file_bytes` 至少为 1024 字节，`maximum_total_bytes` 至少比它多 2048 字节。摘要单段上限为单文件上限与剩余额度一半的较小值。诊断对象超过 16 KiB 时仅保留关联序号和 `diagnostic_oversize` 标志。完整行超过段上限仍会丢弃。目录读写失败后按维护周期重试，核对丢弃和持久化错误计数。同一目录中的写入进程使用目录锁串行检查额度并创建分段。文件名中的 `-cap` 后缀标明该段预留字节数。活跃文件以段上限计费，关闭后按实际长度计费。共用目录的进程应使用相同总额度。
- 日志写入数在缓冲区刷新成功后更新。写入或刷新失败时，未获确认的整批记录计入丢弃数，部分记录可能已经到达文件。丢弃通知在写入恢复后重试。清理时仅删除已取得独占锁并重新确认长度为零的空段。刷新成功不保证断电持久性。
- 学习状态中的 `status_errors` 累计公共与控制学习状态的编码、投递或写入错误。两类状态各限 1 MiB，失败时旧文件可能仍在，需核对其中的 WAL 位置。`dropped_background_notes` 记录后台说明队列丢弃量。检查 `touch_budget_interruptions`、`labels_budget_refused`、`truncated_budget_refused` 和 `traces_refused`，区分容量不足、标签尚未成熟与真实零成交。交易命令的效果时延缺证计入 `effects_unproven`。
- 运行窗口用 `roles_awaiting` 和 `roles_spilled` 查看等待成交角色更正的总数和文件索引条数。学习状态对应手续费的指标为 `fees_awaiting` 和 `fees_spilled`。文件索引分批迁移，旧快照释放后才能回收旧段。未结身份持续增加仍需磁盘空间。核对 `booking_read_errors` 和磁盘余量，避免将缺证窗口当作完整统计。

日常诊断先核实实际运行 SHA，查看现有 status、model_lifecycle.json、control-learner.json、public-learner.json、runlog、journal；按 request_waits→各 feed/clock→账户/保护→public scorer exposure→release stages/last_refusal→control installs→baseline/candidate coverage→decisions→Desired/Attempt/Effect→Fill/refill/labels 追查首个失败。系统活着或模型不断安装不能证明可发单；无正 B 与 Unknown、未覆盖、非法分开。过载先查处理吞吐、积压时间和真实 stage 成本，不只重启或扩大队列。所有性能/经营研究、冷升级和反馈记录按 [实施状态](IMPLEMENTATION_STATUS.md) 与 [RSI §6.4](FINAL_SYSTEM_DESIGN.md)。

### 计算阻塞（最终规范 §4.4）
使用现有 last_refusal、ReleaseMetrics.stages 记录失败阶段、状态/边/标记、退出率来源、CPU/steal/RSS/cgroup v1/v2、积压年龄、完整候选及 Fit/CatchUp/Solve 前进性。#924 台架 OOM 与 #925 东京 CPU deadline 分开；数据覆盖/价格响应/NaN 与算法并行修。不得盲目扩大预算/经济视界/TTL、放宽财富证书或强制报价；适用旧发布可服务，其余明确 Unknown/合法 Keep/Wait/必要保护。验收同等有效覆盖下的尾延迟改善、首份/连续发布、补单与真实学习，未测不宣告通过。

### 最小充分交易准入排障（FINAL_SYSTEM_DESIGN §6.1.1）
有价值无单时先区分实际合法域、真实读数、B 下界、当前切面/权威依赖、Attempt。使用现有拒绝记录核每一门的实际消费者；局部不确定性只影响依赖该输入的候选，真实共享账务/权限/保护故障仍阻断。禁止追加统计成熟/全域覆盖/排名完成门，禁止关掉真实安全以追求报价率。已证正 B 的合法候选不等无关后台诊断；验证仍适用旧域、单侧不对称深度、独立保护及真正缺失的反例。

## 高频运行验收与交班

按 [高频经营合同](HFT_VOLUME.md) §§2、6 核对 UTC 日界、周界、滚动量、权益、费率代次和资格报告。记录归档覆盖、重复/缺失交易、未知流动性标志及未结在途。报告延迟、量落后或未获返佣不得触发追单。目标机同时记录 Trader 与 Watchdog 常驻、峰值、积压、租约空档和跨版本有效估值。恢复后核对账务、订单、学习水位、未成熟标签和滚出量。先用确定性输入检验，另获授权后才进行真实经营验证。

### 已核清期间的跨格式交接

常规 update 拒绝异版。独立 migrate 接受与 update 相同的参数，只承接固定源提交 14067bd3 和规定的 232 → 239 格式组合。仅适用于已授权 SOLUSDC 且没有入选经济决策、未耗损、空仓、无订单、无未决和无缺费的源期间。停机后必须取得本次停机回执，旧程序两次严格验链、核对同一个链头、核对最后完整核账及停机后缀。异常退出时先核验活动版本、原账本、封存目录、服务和保护状态。禁止删除文件重试。

保留配置、授权和围栏。按链头归档原 WAL、检查点、学习文件和报告，主 WAL 最后移动。旧程序的时钟锁随源报告保存，新 WAL 先持久化相同锁，必须重新取得有效时间证据并完成全量核账。旧模型、学习参数和旧的请求可用量不复用。启动后必须重新读取交易所额度，并核实独立保护。新旧窗口分别记账。

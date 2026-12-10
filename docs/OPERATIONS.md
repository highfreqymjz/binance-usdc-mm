# 实时运行、保护与恢复

系统清理和迁移边界见[迁移清单](SYSTEM_INVARIANTS.md#5-迁移与交接)。本文件只规定运行、保护和恢复操作。

值班以[最终设计](FINAL_SYSTEM_DESIGN.md)、[同版验收](IMPLEMENTATION_STATUS.md#第一阶段生产资格不要求已证明盈利)和已安装发布为准。恢复及历史账务依赖的 WAL 按实际水位保存。

**启动与预热。** 核对构建与授权、账户模式、费率、持仓、活动订单及在途命令。桥接深度快照并核验私有回报覆盖。在同一切面恢复 Core 和 Trader 学习状态。事实缺口限制相关动作，独立保护及核账继续运行。

**报价。** 普通 Maker 在合法域内比较 Wait、Keep、Post、Cancel 与 Amend，并按实际余量与订单代际生成差量。同一共同 H 的经济 Rollout 读取含队列/在途状态的参考 V；H 不是 TTL，工作订单机会和未决责任随实际事件复核保留。最新接管进度见[实现状态](IMPLEMENTATION_STATUS.md)。

Trader 消费 Core 已提交的唯一事件增量。后台使用不可变切面拟合和求解，事件侧按身份、授权、适用域与水位安装完整结果。运行中核对模型/控制版本、状态年龄及 writer/driver gap。

**恢复与核账。** 原子提交当前账户/订单状态、去重水位与未决命令索引。发单前持久化唯一意图和命令身份。重启获取新租约并隔离旧发送者，逐个向交易所查询未决订单，按真实成交身份核销。针对断流窗口查询成交及费用，按去重身份补记缺失事实。请求结果不明时保持 UNKNOWN 并占资，禁止盲目重发。快照损坏或账户无法对齐时冻结增险，保留撤单与核账，报告未结义务。当前格式 WAL 和检查点共同恢复已提交事实及未结义务。

**到期和停止。** 固定 T 到达后撤除增险单，继续核对在途命令。后续在有效处置授权内可被动退出或使用 reduce-only Taker 减仓，期间继续计费并记录真实库存。处置授权到期遗留仓位须告警并移交。记录停机时的仓位、未决命令、成交水位和责任人。

[部署与运维入口](../deploy/README.md) · [首次连接](#首次连接) · [验收](IMPLEMENTATION_STATUS.md#第一阶段生产资格不要求已证明盈利)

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

范围：`crates/exchange-connectors` 中全部 Binance USDⓈ-M REST 调用（`rest.rs` 的 `Query`、`service.rs` 保护写、`execution.rs` 保护撤单/处置单、`stream.rs` 深度快照与 listenKey、`clock_check.rs`、`binance_history.rs`）。权重为官方文档值（REST 见 `binance_request_load.rs` 顶部所列 REST 页面；WS 见下列页面），均未经实盘核验；运行时以每个应答的 `X-MBX-USED-WEIGHT-*` / `rateLimits` 记账。频率按 `mm-mkconfig.py` 生成的配置：`recovery.refresh_ms=2000`（轻刷新），`light.full_spacing_ms=60000`（完整核账最短间隔），`commission_refresh_ms=300000`，`clock_check_interval_ms` 默认 300000，listenKey 续期 30 分钟，deadman 续期按 `safety_policy.renewal_interval_ms`。

规则（最终设计 R4 收尾第 12 行）：实时事实优先订阅流；有语义等价 WS API 方法的频繁查询优先 WS API；REST 只保留无等价 WS 的规则、历史账务、核账、初始化/恢复必要资源和独立保护；不为消灭 REST 牺牲证据、权限或可靠性。WS API 与 REST 的 IP 权重是两个池（REST 单/批下单、改单、撤单同时计入 WS 池），ORDERS 按 UID 共用。

WS API 方法清单（USDⓈ-M，`wss://ws-fapi.binance.com/ws-fapi/v1`）：`order.place`/`order.modify`/`order.cancel`/`order.status`、`algoOrder.place`/`algoOrder.cancel`、`account.status`/`v2/account.status`、`account.balance`/`v2/account.balance`、`account.position`/`v2/account.position`、`depth`、`ticker.book`、`ticker.price`、`userDataStream.start/ping/stop`、`session.logon/status/logout`。文档没有 `time`、`ping`、`exchangeInfo`、`openOrders`、`accountConfig`、`symbolConfig`、`commissionRate`、`premiumIndex`、历史成交/订单/收入、`countdownCancelAll` 或批量撤单的 WS 方法。

| REST 端点（权重） | 用途 | 频率 | WS 等价（权重） | 决定与理由 |
|---|---|---|---|---|
| `GET /fapi/v3/account`（5） | 轻刷新账户快照：钱包、权益、可用保证金、外部仓位检查 | 每 2 s（轻刷新）；完整核账前后各 1 次 | `v2/account.status`（5，WS 池）：字段同 V3（按代码实际读取的字段逐项核对的结论，不是官方声明）（顶层合计、`assets` 含 `walletBalance`/`marginBalance`/`availableBalance`、`positions` 含 `symbol`/`positionSide`/`positionAmt`） | **轻刷新迁移到 WS**：频繁且语义等价。走普通命令连接 `CommandIo`，`Kind::WsAccountRead` 经 Core 预算准入（`ws_account_read`=WS 池 5，`validate_capability_costs` 校验下限），授权围栏与记账窗口检查同 `order.status` 查证；应答 `result` 作为证据体入 WAL，`rateLimits` 记到 WS 池。无发送中的命令连接时轻刷新仍读 REST（读请求不改变交易所状态，不因连接缺失放弃健康续期；REST 负载检查按此最坏情况保留这两项）。完整核账保持 REST，不依赖交易连接。 |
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
| `POST`/`PUT /fapi/v1/listenKey`（1） | 私有流创建与续期 | 连接时 + 每 30 分钟 | `userDataStream.start`/`ping` | 保留：低频；私有流生命周期不绑定交易连接。 |
| `POST /fapi/v1/countdownCancelAll`（10） | deadman 续期 | 每个续期间隔 | 无 | 保留：独立保护。 |
| `DELETE /fapi/v1/allOpenOrders`（1）、`DELETE /fapi/v1/algoOpenOrders`（1） | 停止时清扫 | 停止/保护 | 无 | 保留：独立保护。 |
| `DELETE /fapi/v1/order`（1，另计 WS 池 1）、`POST /fapi/v1/order` reduceOnly（ORDERS 1） | 保护撤单、处置减仓 | 保护/处置时 | `order.cancel`/`order.place` | 保留：独立保护路径，交易 WS 故障时仍须可用；普通 Post/Amend/Cancel 已只走 ws-fapi。 |
| `main.rs query …`、`mm-mkconfig.py` 证据读取 | 运维/生成配置的一次性只读 | 人工 | — | 保留：非运行期。 |

`order.modify` 的 `modifyId`：官方 Modify-Order 页（WS 与参数表）列出可选参数 `modifyId`（INT64，“User-defined modification identifier, returned as-is”，不校验唯一性），故普通改单继续发送 `modifyId`=命令 id。

Ed25519：`command_key=ed25519` 时命令连接每条连接先 `session.logon`（权重 2），之后命令不再带 `apiKey`/`signature`，仍带 `timestamp`/`recvWindow`；选择规则写在 `mm-mkpolicy.py --command-key` 与 `mm-mkconfig.py`：已有获授权的 Ed25519 密钥则优先，没有才用 `hmac`，工具不新建、不变更、不读取密钥。

文档 URL（2026-12-09 查阅）：
- 通用信息、限额池、`session.logon`：https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-api-general-info
- `v2/account.status`、`account.status`、`account.balance`：https://developers.binance.com/docs/derivatives/usds-margined-futures/account/websocket-api/Account-Information-V2 ，https://developers.binance.com/docs/derivatives/usds-margined-futures/account/websocket-api
- `v2/account.position`、`account.position`、`order.*`、`algoOrder.*`：https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/websocket-api/Position-Info-V2 ，https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/websocket-api/Modify-Order
- `depth`、`ticker.book`、`ticker.price`：https://developers.binance.com/docs/derivatives/usds-margined-futures/market-data/websocket-api
- WS API 目录（含 user-data-streams）：https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-api

## 连续做市运行与放行

按 [实施与验收](IMPLEMENTATION_STATUS.md) 先完成生产闭环；取消独立统计及容量前置任务。实际数据、经济与资源测量复用生产消费者和已授权事实；不启动额外 Real、探测写权限或恢复回测/Shadow。普通经营放行仍以第一阶段资格与明确批准为准，不以历史私有样本数作为发送门。

普通服务必须使用最新已批准的完整 R4 中心化增量均匀化价值表 release；源码/数学与现场验收分别记录。运行期间每个相关事件触发当前经济重估，已有订单与空侧补单优先，不等待后台中心化均匀化价值表求解或扩覆盖；部分成交重估余单而非自动撤销。参数/参考快照只在实际依赖适用时复用，不能靠延长 freshness 掩盖失效。前台权威事实、租约、保护和发送持久屏障不让位于学习/求解。

值班按 [数学及高频验收](IMPLEMENTATION_STATUS.md#第二阶段授权内真实经营研究) 记录真实事件与决策频率、计算分段、发送生效界、双侧确认在簿时间、全部空档原因、fill-to-refill、单位净收益及周转。普通决策 P99≤5ms 是待验收工程 SLO。长期正机会却无法补单属于性能失败。实际账户费用、Funding 和未结责任均入账。

读数位置（只读，不是策略门）：运行日志 `operating_window` 与状态快照 `window/run`。有结构化来源的空档按最终规范 §6.3 汇总为 `{ask,bid}_r4_{no_positive_b,illegal,condition_missing,value_not_applicable,numerically_unresolved,compute_budget,pending_obligation,protection}_ns`；原因只有自由文本或随遗漏截断丢失的（`decision_unknown`、`candidate_refused`、`no_candidate`、`no_review_due` 及无原因时段）计入 `_r4_unattributed_ns`，不猜测归类；各类之和等于 `{side}_empty_ns`。该侧保留的遗漏中有 `UnvaluedModel`（缺适用律或价值）时记 `{side}_gap_condition_missing_ns` 并计入条件缺失；同侧另有已估值但无正 B 的价位时以无正 B 为主原因、条件缺失为并发原因；决策最多保留 4 条遗漏，故此项为下界。「数值未分辨」按侧计时：select 在决策只保留选中计划之前，按侧记下是否有该侧 Post 的计划符号未分辨（Â+ε>0≥Â−ε，`LiveStatus::numerical_unresolved_posts`，[卖, 买]）；该侧保持基准时它先于「无正 B」成为主原因（`{side}_gap_numerically_unresolved_ns`，归入 `_r4_numerically_unresolved_ns`）；同一侧同时有条件缺失（`UnvaluedModel` 遗漏）和未分辨的 Post 时，主原因也记为「数值未分辨」，条件缺失作为并发原因计入 `{side}_with_condition_missing_ns`。「模型未识别」仍是整个决策的标签，只按决策计数；它按侧的部分是上面的条件缺失（`UnvaluedModel` 遗漏）。有正 B 的覆盖按时间计，两组读数：`positive_b_ns`÷`authorized_ns`（及 `positive_b_observable_ns`÷`observable_authorized_ns`，分母为行情与账户事实均可用的授权时间）只计「上一次决策选中正 B 命令」到下一次决策之间的时间，挂单在簿而决策选 Keep 时不计，稳态下接近 0；`valued_quote_ns`÷`authorized_ns`（及 `valued_quote_observable_ns`）计「至少一侧订单在簿，且上一次已估值决策选了正 B 或保持现任」的时间，这才是模型选择并保持报价的覆盖。门控关闭（停机、deadman、断流等）期间两者都不计。决策计数：`decisions_positive_b`、`decisions_positive_b_proven`、`decisions_ranking_unproven`、`decisions_search_incomplete`、`decisions_model_unidentified`、`decisions_numerically_unresolved`、`decisions_no_positive_edge`、`decisions_without_live_status`。延迟分段（含排队）见 `segments` 的 `latency_*`：`latency_decision_cut_to_proposal`、`latency_ingress_to_applied_decision`、`latency_attempt_to_durable`、`latency_attempt_to_send`、`latency_send_to_ack_ws`（普通命令经 ws-fapi 的往返）、`latency_send_to_ack_rest`（保护撤单与处置单经 REST 的往返）、`latency_refill_to_send` 等。后台发布在 Trader 线程上的耗时见 `model_lifecycle.json` 的 `timings`（读报告、安装/切换含 WAL 记账、市场记忆重建，最近值与最大值）；求解本身的墙钟/CPU 见 `learning.background.kinds.control_solve`。`mm-report.py` 的 `operating_quotes` 只汇总已关闭的窗口。

**线程放置（`learning.background.placement`）。** 调度由操作系统完成，不另设调度器。Trader 启动时只读一次目标机：允许的 CPU（`sched_getaffinity`，已含 cpuset/taskset）、`/sys/devices/system/cpu/cpuN/topology` 的物理核与 SMT 兄弟、`/proc/interrupts` 的逐 CPU 中断数。允许集中有至少两个完整物理核时，事件线程绑到中断最少的物理核（同数取 CPU 号最小者）的第一个硬件线程，其 SMT 兄弟空置，其余线程（网络、命令、写者、学习）在剩余 CPU 上运行，后台仍为 nice 19 或 idle 类；不足两个完整物理核或拓扑不可读时不绑核。源码不指定任何 CPU 号；`reason` 为 `EventCoreReserved`/`TooFewPhysicalCores`/`TopologyUnreadable`/`PinRefused`/`Unsupported`。如需改变放置，由运维用 cpuset/taskset 改变允许集，而不是改源码。

主机 CPU 积分/steal、内存及磁盘分别核验；有界后台合并任务，停止非必要 profiler/日志，不能持续耗尽额度。仅在维护者批准且完成源码/数学合同后进行现场；禁止为取证强制发送。保留已有保护授权和独立 Watchdog。

授权变更后的报价空窗：Trader 只用与 Core 当前授权摘要相同的 Value release 报价（`State::compatible_release`）。更换 mandate 并以新配置重启 Trader 后，到 Learner 以新授权发布新的 Model+Value release 为止，所有经济决策为 Unknown、不挂新单；保护、撤单与处置不受影响。计划授权变更时应预留一次发布耗时的无报价时段。确认恢复报价看 `model_lifecycle.json`：`published_control_sha256`（Learner 已发布）在**重启之后**变为新值，且 `control_sha256`（Trader 已安装）与之相同、`phase` 为 `active`；只看到前者更新说明发布尚未安装。安装不检查授权摘要，重启前旧授权下的发布也可能被安装并显示 `active`，因此还要确认运行日志 `decisions_unknown` 不再增长、拒绝原因中不再出现 "solved under another authorization"。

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
$BIN --venue binance --environment live --symbol "$SYMBOL" query server-time --state-dir /tmp/mm-check
$BIN --venue binance --environment live --symbol "$SYMBOL" query instruments --state-dir /tmp/mm-check
$BIN --venue binance --environment live --symbol "$SYMBOL" query book --state-dir /tmp/mm-check
$BIN --venue binance --environment live --symbol "$SYMBOL" query mark --state-dir /tmp/mm-check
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
- [ ] 未来经用户批准 Real 时，委托需声明**绝对截止 T、终端处置 g、方向及明确授权的限制、已存在和在途订单共同可达敞口、经营授权**；正常新风险必须合法 Post-only Maker，只读阶段记录实际账户模式和可见规则。终点后仅在处置授权范围内选择主动或被动减仓，保留残仓义务。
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

1. 连续恢复：账本上仍有学习检查点同切面 L 的 Core 检查点，且 L 之后的记录都在。统计从 L 逐条观察到账本头，包括应急期间的成交、撤单、费用与两次 `Restart`。`continued_from = L`，`unobserved` 为空。
2. 带缺口续接：L 之后的记录或 L 处的 Core 状态已不在账本上。统计从 L 的检查点接到账本上最早的、晚于 L 的 Core 检查点 G，再逐条观察到账本头。`unobserved = {after: L, through: G, saved_cut_authenticated, reason}`；保留的 WAL 仍含 L+1 这条记录时（交还后它常是账本首条记录），用它携带的前驱链哈希认证 L（`saved_cut_authenticated = true`），否则该检查点只凭部署身份和与 Core 已验证切面、计数不矛盾被接受（`false`）。账本在 L 处另有一条链（L 处的 Core 检查点或 L+1 记录的前驱哈希与学习检查点不符）时不续接，落入第 3 种结果。L+1..G 的记录不进入统计，L 时仍未成熟的标签按重启处理：未到期 markout 记为 unavailable，在途命令、未终结订单曝光、队列代际、未平库存片段和未结束经营窗口均按中断删失，不记零成交、拒单或确认延迟。
3. 没有可续接的学习检查点（文件缺失、身份或版本不符、内容与 Core 已验证切面矛盾）：从账本保留的 WAL 重建，重建也失败才在账本头空起步。WAL 从第一条记录起完整保留时（新实例、新 WAL）重建含全部历史，不算丢失；WAL 已有回收或空起步时 `history_lost` 写明原因，这份统计及其后写出的学习检查点带 `statistics_began_without_history` 标记。此时 `control-learner.json` 的 `execution_law_withheld` 列出统计少于已安装模型执行证据的计数，已安装且切面已验证的模型在原地切换（市场记忆基不变）时沿用其执行律，直到统计不少于它；模型需退役重装或没有已安装模型时，按现有统计在当前切面如实出律。

学习检查点不做跨版本兼容：其他版本的检查点被拒读并走第 3 种结果；四个命令结果计数不落盘，每次成形后由 Core 保留的命令重数。

交还操作须满足（主机脚本不在仓库内，按此核对）：

- 保留实例状态目录下的 `trader-learning-v18.json.gz`，不随旧主 WAL 一起删除或移走。文件缺失时走第 3 种结果。
- 提升应急账本时保留旧主账本的 Core 检查点文件（`core.wal.ckpt*`，与提升后的检查点同名规则、同目录）。应急 WAL 尚未回收分叉前缀时，其首条记录紧接检查点 C，Trader 可用 C 的状态做第 1 种连续恢复；这些旧检查点不被 Core 选作恢复起点（有更新的应急检查点），下一次 Core 检查点完成时按保留数清除。
- 接管后尽早交还。应急进程写满保留数的检查点后会回收更早的 WAL，分叉前缀和应急初期记录随之不可读，只能得到第 2 种结果；缺口内的账务事实仍在 Core 账本和检查点里，只是学习统计无法逐条观察。
- 启动后核对 `learning.continued_from`、`learning.unobserved`、`learning.history_lost` 与 `execution_law_withheld`，并确认随后写出的学习检查点落在当前账本的切面上（Trader 在第 2、3 种结果后会立即请求一次检查点）。

命令结果按 Core 保留的权威身份核对。恢复或重新成形后的首次对账记录已回答 Post、拒单、已回答 Amend、交易所终止及未知/未回答，后续按新事实增量更新。未知/未回答不作为成功或拒绝标签，只有可归属的时间进入时钟与删失估计。`learning.commands` 与 `control-learner.json` 的 `command_reconciliation` 记录切面、计数、状态分布、可用确认时刻样本及队列代际。

冷启动按最终数学规范 §3–6：从有依据的公开条件律、真实命令时钟和队列信念建立联合生成元；后台发布同一反应式价值表，前台以合法计划的提交后状态评分。无固定私有样本门，无旧 H/仿射求解器、假基准或默认估值；实际模型缺口仅影响相关动作，权威责任和独立保护继续。

**一次性学习证据导入（`learning_import`，`model_lifecycle::evidence_import`）。** 新实例（新 WAL）首次形成统计时，可提供前任实例的 `config.json` 与学习检查点（`mm-mkconfig --learning-import-config … --learning-import-checkpoint …`；此时新实例沿用前任的模型时钟原点）。仅当新账本从第一条记录起完整可观察、且从未有本实例检查点时导入一次；导入记录（来源身份、来源切面、检查点 SHA-256、已导入块、丢弃块及原因）随统计保存，之后由本实例检查点延续，不再导入。逐块判断：同一标的为前提；公共律块（市场统计、处置深度、触价深度、资金费校准、公共 Hawkes 律、Official-Mark 律、公共服务层）要求公共学习策略相同；执行块（自有执行、经营窗口、库存退出、回报时钟、零时观测）另要求生命周期策略与执行协议相同；授权相关块（经营约束、前任窗口的终端处置观测、最后拒绝）与流准入状态从不导入；块内任一非零记录序号/链哈希指向前任账本的记录，不能在新账本延续，丢弃并由新账本重新学习；不能按本构建类型解码的块丢弃；前任最后接收时间必须早于新账本第一条记录。导入块中未结束的标签与暴露按重启处理（中断/删失，不计零）。结果写入 `history_lost`/形成说明。

运行中观察失败不再清空统计：后台线程重读学习检查点，在该检查点是本写者保留的 Core 检查点切面或近期链切面时，从它接到当前账本头，失败记录所在的区间记入 `unobserved`；无法认证时才空起步并写 `history_lost`。

## 经营切换与当班核对

人工解除统一使用 `clear-halt` 的三个子命令。`compliance --state-dir DIR --sha256 SHA256` 核对被复核文件的精确摘要并封存该文件。`request-cooldown --config CONFIG --blocked-until-ms MS --note NOTE` 要求停机、取得 WAL 写锁并匹配已记录的冷却终点，合规停机文件存在时拒绝解除。`operator --config CONFIG --halt REASON --confirm-halt REASON --note NOTE` 仅允许解除 `external_algo_order` 或 `margin_call`，要求停机和重复确认原因，解除后重新核账。冷却及人工停机解除写入 Core WAL、Runlog 和告警。

值班按[动作权限与恢复](SYSTEM_INVARIANTS.md)依次处理保护、授权、账户或行情缺口、快照资格及经济排序。收到送达状态未知或迟到成交时冻结受影响的新增，查询原命令身份并补核真实成交、费用和残量。停止发单后持续跟踪全部未结义务。到 T 结束普通经营，到 T_g 核对处置状态，若仍未结清则记录残余敞口、通知当班责任人并核验独立处置权限。

事故记录包括触发原因与时间、事实及快照水位、涉及订单及请求身份、保留义务、保护返回、恢复证据和责任人。恢复前复核私有流及盘口覆盖、资金和订单、当前模型与快照、授权及请求额度。按[分阶段放行](IMPLEMENTATION_STATUS.md#第一阶段生产资格不要求已证明盈利)留存通过记录。

切换前留存累计真实 Maker 成交额、净财富、参考权益、风险触及、当前快照身份与未结义务。Trader 按事件水位测量积压、P99/P99.9、完成决策数以及各类结果、空侧时段的时长和分母。历史探针在旧账中单独归因。正式经营按授权期对账成交额、成本和退出后的累计净利润。

允许报价的执行服务须配置 `model_lifecycle` 和 `core.mandate.operating`。仅执行紧急保护的服务可单独运行。

`operating-report` 使用实例配置核对检查点的环境、账户和部署绑定，并在报告中列出环境与部署标识。它读取包含关账切面的当前 Core 检查点，关账后的轮转检查点也保留该切面。开账早于 T，关账在 T 或之后发起。开账与关账切面取自账户核账完整、无挂单与在途命令、费用完整的对账；开账持仓不必为零；关账在处置截止前须已平仓，使处置期的退出成交、费用和 Funding 都计入本期，只有到处置截止仍未处置完的库存才带仓位关账。有持仓时按对账时刻时效合格的官方 Mark 计算持仓价值，没有合格 Mark 就不取该切面；亏损预算的权益锚是期初切面的交易财富（现金加持仓价值）。每个切面同时记录与交易所账户的逐项核对：现金项（账本精确现金对交易所钱包余额减持仓均价名义额，及对账允许的容差），以及同一次账户读取授予账户健康后的权益项（交易所保证金余额即钱包加未实现盈亏、交易所 Mark、持仓价值残差、总权益残差），残差原样输出。启用 Core 检查点时，新的关账切面在该次账户读取的账户健康应用之后触发下一次检查点写入，使检查点带有权益项；那次健康未补入权益项时，该项保持未知。从 WAL 恢复出尚未入检查点的关账切面也会触发写入。报告从检查点内的成交、费用、Funding 和现金记录重算精确交易现金差，再加上两切面持仓价值之差得到交易财富变化，收益率按交易财富变化计算，并输出两处 WAL 锚点、资本占用、决策和命令尝试计数。资本占用按 Core 应用时钟累积。新开账期间报告观察到的资本中性盯市回撤。纳入计算的切面须确认仓位且费用完整，持仓时还须有时效合格的官方 Mark。报告单列跳过的切面数，包含重启和时钟中断。缺少开账基准时两个字段均为空。连续市场路径的最大回撤仍需独立取证。有敞口的时间段缺少标记价、投影有缺口或现金差额不一致时拒绝输出。每单位账本成交额净收益以包含退出成交的全部账本成交额为分母。Maker 名义成交额按关账前取得的交易所标记统计，合并同一成交身份的迟到标记和订单归属，并单列识别单与非识别单。自成交双边归因仍待核验，合格 Maker 成交率为 NotVerified。

```sh
exchange-connectors --venue binance --environment "$ENVIRONMENT" --symbol "$SYMBOL" \
  operating-report --config "$INSTANCE_CONFIG" --checkpoint "$CORE_CHECKPOINT"
```

成交与现金按权威账本实际新增的身份计数，迟到费用按入账差额计入，重复通知不重复累计。当前账本每个交易所成交 ID 只能保存一条记录。有成交的报告会把自成交双边归因标记为证据不足，Maker 名义额仍需核验后才能用作经营表现证据。

WAL 回收前核对关账、Trader、学习状态及 Watchdog 接管所需的最早可恢复切面。

报告列出两处 WAL 链与核账身份、期间去重成交、交易所标记的 Maker 名义额、10⁻¹⁸ 结算单位的精确交易现金变化及其重算、已入账成交费用与 Funding、其他交易现金、外部资本流计数和净额、决策数与带命令的决策数。报告生成时核对请求合约和检查点的适配器绑定。费用和 Funding 使用实际入账金额。

## 部署前目标机实测清单（#408 第一阶段第 3 条）

这里只写测量方法和判据。测量本身需要维护者批准后才能进行，批准前不登录目标机、不启动实例。测量只用现有 Trader、运行日志、状态快照和 `mm-report.py` 的读数，不另建采集服务。如果测量需要普通经营在簿，也属于真实经营，必须事先另获授权；没有授权时只能在 Wait/保护状态下测，而这种结果不能作为性能 PASS（最终规范 §8：不得以大量 Wait/Unknown 冒充性能）。每项结果都绑定源码 SHA、构建、配置、Model/Value 发布身份和 WAL 水位；缺任何一项就记 NotVerified。

**采样范围。** 同一实例上连续运行，覆盖以下全部：
- 至少一个交易所实际 Funding 周期（以合约当前 `fundingIntervalHours` 为准），并包含一次结算；
- 至少一次后台 Model+Value 发布及其安装；
- 活跃时段和清淡时段。

延迟分位数只在样本足够时报告：P99 至少要有约 100 个样本（尾部才有 1 个点），报告时同时给出样本数和 `quantiles_are_bucket_upper_bounds` 标记。样本不足时写「样本不足」，不报 PASS。

**perf 约束（2 vCPU 突发型主机）。** 只做短时采样：每次都加 `timeout`，比如 `timeout 30 perf record -F 99 -g -p <pid>`。不在目标机上运行 `perf report`，数据拷回本机分析。每次采样结束后，以及每次 ssh 断开后，都要运行 `pgrep -x perf`，确认没有残留 perf 进程，有就先停掉再继续。perf 会消耗 CPU 积分，采样之间留间隔，并同时观察 `host_cpu_steal_ticks`。

| 测量 | 读数（运行日志 `operating_window` 和 `latency_*` 记录 / 状态快照 `window`、`run`、`segments` / `mm-report.py`） | 判据 |
|---|---|---|
| committed cut→Diff P99（含排队） | `latency_decision_cut_to_proposal`（含工作线程排队与编码）；对照 `latency_ingress_to_applied_decision`、`latency_decision_due_to_proposal` | P99 ≤ 5 ms（规范 §7 SLO），同时给出样本数；只统计已估值决策窗口，`decisions_unknown` 占多数的窗口不算 |
| 纯计算 | `latency_decision_compute`；`scan_elapsed_ns` | 单独报告，不和排队混在一起 |
| WAL | `latency_attempt_to_durable`、`core_fsyncs`；`mm-report.py` 的 `storage.core_wal_bytes` | 报告 P99 和每窗口 fsync 次数；WAL 增长在磁盘余量与回收之内 |
| 发送/生效 | `latency_attempt_to_send`、`latency_send_to_ack_ws`、`latency_send_to_ack_rest`、`latency_send_to_first_fill`、`latency_refill_to_send`、`latency_refill_to_resting` | 报告分位数；ACK 不等于 effect，生效时刻不可直接观测，只报 ACK |
| 资源峰值 | `rss_window_peak_bytes`、`memory_available_bytes`、`psi_memory_*`、`psi_cpu_some_us`、`host_cpu_steal_ticks`/`host_cpu_total_ticks`、`process_cpu_ns`、`event_thread_cpu_ns`；`mm-deploy.sh status` 的 cgroup CPU/内存 | 没有 OOM 或 cgroup 上限事件；报告 steal 份额，steal 持续偏高时停止测量，以免耗尽积分 |
| 后台发布耗时 | `model_lifecycle.json`：`learning.background.kinds.control_solve`（`last_wall_ns`、`last_cpu_ns`、`stopped_units`、`deferred`）、`learning.reference`（`renewals_started`、`minimum_renewal_lead_ns`、`maximum_renewal_pass_ns`、`handovers_after_end`、`unserved_total_ns`）、`timings`（Trader 线程上读报告、安装、重建记忆的耗时） | `handovers_after_end` 为 0，或者给出原因；报告求解墙钟时间和它占发布期限的比例 |
| 每次换模型的完整求解成本 | `control_solve.last_cpu_ns`；`timings.control_encoded_last_bytes`/`control_encoded_maximum_bytes`（快照编码大小）；每次安装的运行日志 `wal_bytes`（WAL 增长；`mm-report.py` 的 `control_renewals`），以及每次求解的 `solve_wall_ns`/`solve_cpu_ns`；`timings.consume_last_ns` | 逐次列出 CPU、编码大小、WAL 增长；WAL 增长率乘以运行时长要在磁盘预算之内 |
| 控制快照续发（#749） | 续发由 `ControlSnapshot::renewal_due` 触发：已过去当前覆盖期的一半。各次续发共用同一个覆盖终点时，续发点依次落在发布窗口的 1/2、3/4、7/8……，每个窗口大约有 log2(窗口长度 / 单次求解墙钟时间) 次完整求解和发布；例如 8 小时窗口、单次求解约 1.8 s 时约 14 次。读数：`model_lifecycle.json` 的 `learning.reference`（`renewals_started`、`last_renewal_lead_ns`、`minimum_renewal_lead_ns`、`last_renewal_pass_ns`、`maximum_renewal_pass_ns`、`handovers`、`handovers_after_end`、`last_handover_margin_ns`、`minimum_handover_margin_ns`、`unserved_episodes`、`unserved_total_ns`、`longest_unserved_ns`）；`learning.background.kinds.control_solve`（`last_wall_ns`、`last_cpu_ns`）；`timings.control_encoded_last_bytes`/`control_encoded_maximum_bytes`；续发前后 `storage.core_wal_bytes` 的差值；运行日志 `{side}_gap_control_expired_ns`、`{side}_gap_control_missing_ns` | 列出每个窗口实际的续发次数，并和 log2 估计对照；逐次列出求解耗时、CPU、编码大小、WAL 增长；窗口终点的报价空档用 `longest_unserved_ns` 和 `gap_control_expired_ns` 衡量，`handovers_after_end` 应为 0。逐次记录：每装一次控制快照，运行日志写一条 `model_lifecycle` 记录，带 `install_ns`、`wal_sequence`、`wal_bytes`（这次安装追加的 WAL 字节数）、`control_encoded_bytes`、`control_cut_age_ns`、`control_cover_left_ns`；`mm-report.py` 的 `control_renewals` 逐次列出并汇总（`wal_bytes_total`/`wal_bytes_max`、求解墙钟与 CPU）。每次后台控制求解结束，运行日志另写一条 `model_lifecycle` 记录，带 `solves_completed`、`solves_stopped`、`solve_wall_ns`、`solve_cpu_ns`（两次记录之间的累计差，通常就是一次求解）。逐次读数已齐全；每次安装另需记录 `LocalContinuation.solve_bytes_per_state`（b_state），由 #779 发布，合并后接入运行日志。`core_wal_bytes` 前后差值可作为交叉核对 |
| 价格带参数（#767） | 在目标机上（批准后进行，不从本机访问交易所）运行只读的 `query instruments`（见「首次连接 / 1. 公开市场事实」），记下 SOLUSDC `PERCENT_PRICE` 的 `multiplierUp`、`multiplierDown`、`multiplierDecimal`，对照实例配置 `core.contract.price_band`（`multiplier_up`、`multiplier_down`、`multiplier_decimals`）。运行时，Trader 每次读取交易所规则都会核对（`instrument.rs`），不一致时拒绝并报 "Binance PERCENT_PRICE differs from the bound price band"。价带以当前 Official Mark（Mark 流当前无缺口运行的最新接收，`State::current_official_mark`）计算，不设固定 Mark 年龄门；分两类统计：本地闸门挡下的报价，看决策遗漏与拒绝原因中的 "quote outside the venue price band around the official mark" 和 "no current official mark for the price band"（计入 `scan_plans_refused`）；交易所拒绝的挂单，看 `operating-report` 命令行回执里的 -4016（高于上限）和 -4024（低于下限） | 三个值逐位相同，运行日志里不出现上面那句拒绝。被拒挂单占比 = 交易所以 -4016/-4024 拒绝的 Post 与 Amend 数 ÷ 已发送的 Post 与 Amend 数，同时报告本地闸门挡下的计划数。交易所以其自身当前 Mark 拒绝的挂单是条件命令结果律的真实拒绝份额，成本由 V 传播；占比持续偏高说明报价距离与价带冲突，需交维护者决定，不在本地放宽。#767 已删除无来源的价格带安全余量；交易所调整参数后，要按新值重新核账配置 |
| 成交预测 Unknown 比例（#754、#810） | 按时间窗：运行日志 `model_lifecycle` 记录的 `forecast_orders`、`forecast_unknown_work`、`forecast_unknown_memory`、`forecast_unknown_law`（Learner 计数的增量）；`mm-report.py` 的 `runtime.forecast_windows`（每个 `operating_window` 的订单数、各原因 Unknown 与占比）。累计：`control-learner.json` 的 `decision_labels.counts`（`opened`、`without_point_forecast`、`corrected_forecast_failures`、`base_forecast_failures`、`forecast_setup_failures` 及 `last_*_error`），其中 `forecast` 为按原因与按叶数 ⌈log₂ L⌉（L = 两侧 Π(ahead+1)(remaining+1)）分档的 [orders, unknown]；`mm-report.py` 的 `learning.fill_forecasts`。未走到求解的失败记在 `forecast_setup_failures`，不计入 orders。`forecast` 另有 `response_unknown_work`、`response_unknown_memory`、`response_unknown_law`（按订单计）：corrected 预测本身给出了，但倾斜响应（∂E[F·ΔM]/∂θ）因资源或精度没形成，这条标签照常计分，只是不进价格倾斜拟合（#847）；运行日志对应 `forecast_response_unknown_*`，`mm-report.py` 的 `runtime.forecast_windows` 单列，不计入 Unknown 占比 | 报告每个窗口的 Unknown 占比，以及工作量、内存、事件律三类各自的占比和按叶数分档的 Unknown 占比；占比随叶数档位升高，说明精确队列分叶超出求解工作量或内存准入，私有校准拿不到标签，需交 A6 私有/A2 处理。缺响应的占比单独报告：偏高说明倾斜拟合的样本被资源吃掉，交负责人判断 |
| 公共服务律（#748） | `public-learner.json` 的 `public_service`（`strength`、`forgetting_per_second`、`cells`、`scored_blocks`、`unscorable_blocks`、`dropped_blocks`、`refused_blocks`、`forward_log_score`、`identified_services_refused`、`identified_without_quote`）；`mm-report.py` 的 `learning.public_service`。上次发布的公共层（还没有发布时为已安装的）只有在累积证据否定它时才换新：各格标准化偏离平方和超过所检格数，即组间方差的矩估计为正（`PublicServiceLaw::refuted_by`、`statistics::departure_identified`），所以关闭一个块本身不会触发模型重建，发布后等待安装期间也不会 | 报告 `identified_without_quote`（节点毫秒内没有报价、不能识别服务量的单笔成交）占被识别打印的比例，以及不可计分块、被拒块的比例；比例偏高说明公共服务律的证据不足，冷启动更依赖结构先验。对照每次求解的模型发布：没有被否定时，`installs` 不应随块数增长 |
| 奖励区间包络来源（A5 诊断） | `model_lifecycle.json` 的 `release_enclosure`：每段自己的奖励项（取到最大半宽的行号与叶类键、奖励区间上下界、半宽、乘数 seconds、贡献 2·seconds·半宽）和处置项（乘数为瞬态因子/离开率）；运行日志 `operating_window` diagnostic 的 `release_enclosure`（最大的一段与处置项）；`mm-report.py` 的 `release_reduction.readings[].enclosure` | 只读诊断。若贡献主要来自一行宽奖励区间（例如处置 IOC 越过改善最优价的成本区间），说明全局取最大半宽放大了整段包络，交负责人判断是否按行计；不改求解 |
| 自有/外部量不可分的删失（#816、#831） | `control-learner.json` 的 `exit_depth_censored`（`ambiguous`、`unscored`，按侧 [卖, 买]）、`exit_depth_scores[].scored`、`touch_depth_censored`（按侧）；`public-learner.json` 的 `window_breaks` 中 "own display ambiguous at the touch or the imbalance levels"（OWN_AMBIGUOUS）；`mm-report.py` 的 `learning.censoring`（处置深度 T 时刻预测的未计分占比、触价移动删失数、OWN_AMBIGUOUS 占全部窗口中断的比例） | 上线后报告删失吞掉的观测比例。占比偏高说明自有挂单常与外部量在同一价位不可分，处置深度律与触价律的样本被系统性删去，需交 A6 私有/公共判断；不改律、不补零 |
| 慢混合（#408，最终规范 §5.1「慢混合或周期性仍可能使 m 接近 Λs」） | 已安装发布的 `ReductionSummary`（`model_lifecycle.json` 的 `release_reduction`、运行日志 `operating_window` diagnostic 的 `release_reduction`）：`mixing_steps_max`（一段求解的最多稀疏步数 m）、`mixing_ratio_max`（各段 m ÷ m₀ 的最大值。m₀ 是不提前停止时所需步数：假设增量跨度一直不收缩、保持第一步的 span(d₀)，Poisson(Λs) 丢弃尾 M1(m)·span(d₀) 加上该节点承接的输入误差达到该段预算（边界层段为舍入水平）的第一个 m。比值与 Λs 大小无关，T/Funding 前的短段和边界层小段不会因为步数下限而主导最大值；带边界层的段为前后各次传播的 m 与 m₀ 分别相加；惰性核竞赛时 m 含两个核的全部步数，交替标记也合并）、`alternating_pieces`（传播中观察到 span(Pd−d) 交替或停滞的段数）、`lazy_pieces`（惰性核 Λ=2·max 离开率胜出的段数）、`incomplete_pieces`（截止时间留下部分值、只带有效尾界的段数）；逐段读数在控制快照的 `ReleasedPiece.mixing`。`mm-report.py` 的 `runtime.release_mixing`（逐发布与合计） | 只记录。`mixing_ratio_max` 等于 1 表示完全没有提前停止（增量没有收缩：慢混合或周期核），明显小于 1 表示增量收缩、提前达到预算；预算在丢弃尾够不到时 m₀ 为空、不计入；配合 `incomplete_pieces`、求解墙钟和 `node_span_error_max` 判断是否需要细化或换数值参数，交负责人 |
| 约化成本与误差 | 已安装发布的 `ReductionSummary`（`ReleasedTable::reduction_summary`）：`model_lifecycle.json` 的 `release_reduction`（每装一个控制快照读一次）、运行日志 `operating_window` diagnostic 的 `release_reduction`、`mm-report.py` 的 `release_reduction.readings[]`。字段：`pieces`、`reduced_pieces`、`fast_rows`、`slow_rows`、`nonzeros_before`、`nonzeros_after`（填充）、`structural_error_max`（USDC）、`unreduced_work_estimate`、`reduced_work_estimate`、`actual_solve_work`、`refusals`（按原因计数）；mm-report 另给 `reduced_work_share`。数值反例见 value.rs 测试 | 约化只在实测有资源净收益、且原方程误差在预算内时启用：`reduced_work_share` < 1，`structural_error_max` 在动作分辨率预算内；`refusals` 逐类报告（例如 `CheaperUnreduced`、`NotEconomic` 说明不约化更省） |
| 直接枚举成本 | `scan_plans_domain`、`scan_plans_visited`、`scan_plans_refused`（其中被请求额度拒绝的计入 `scan_plans_quota_refused`，按计划计数、不分侧，只有实时决策有）、`scan_budget_ended`、`scan_elapsed_ns`、`scan_quantities_valued`、`scan_prices_uncovered` | 每个计划的成本 = `scan_elapsed_ns / scan_plans_visited`；`scan_budget_ended` 与 `prices_uncovered` 都要报告；只有枚举实测成为瓶颈时才考虑剪枝 |
| #752 参考策略提案权重退回 | 已安装发布的 `ProposalWeights`（`ReleasedTable::proposal_weights`，字段 `bands`、`fallback_bands`、`occupancy_error`）：`model_lifecycle.json` 的 `release_proposal_weights`、`operating_window` diagnostic 的 `release_proposal_weights`、`mm-report.py` 的 `release_reduction.readings[].proposal_weights` 与 `proposal_fallback_share`；为空表示该发布没有计算权重 | 报告退回比例 `fallback_bands / bands` 和 `occupancy_error`；退回比例偏高说明到达流量权重不可用，需交 A2 处理 |
| 正机会可估覆盖 | `valued_quote_ns`、`valued_quote_observable_ns`、`positive_b_ns`、`positive_b_observable_ns`、`authorized_ns`、`observable_authorized_ns`、`decisions_positive_b`、`decisions_positive_b_proven`；`mm-report.py` 的 `operating_quotes` | 两个分母（授权时间、可观测时间）都报告；只做记录，不设固定在簿率门 |
| 八类无报价原因分布 | `{ask,bid}_r4_*_ns`（含 `unattributed`）、`{side}_gap_*_ns`；`operating_quotes.sides.*.classes_sum_to_empty` | 各类之和等于空档时间；`unattributed` 占比偏高说明结构化原因字段缺失，需交 A3/A0 补上 |
| 请求窗口基线（#750：driver 每轮用 `open_exclusive_windows` 补齐基线） | 状态快照 `requests`（`ready`、各维度的 `last_window_used`、`peak_window_used`、`blocked_until_ms`、`throttle_streak`）；运行日志中 `RequestExclusiveWindows` 被拒的故障记录；Unknown 原因 "request windows unavailable" 的次数 | `ready` 一直为真；没有 exclusive 窗口被拒；Unknown 原因里不出现 "request windows unavailable"；`{side}_gap_request_cooldown_ns` 能由真实限频解释 |
| 刷新沿用率（#813，规范 §6.2） | 运行日志 `model_lifecycle` 记录的 `release_refresh_passes`，按 detail 末尾的 `RefreshOutcome`（`Reused`、`MayChange`、`CoverageMiss`、`Unbounded`、`Capped`）分类；`mm-report.py` 的 `runtime.control_renewals.release_refreshes` | 沿用率 = `Reused` ÷ 全部刷新次数。报告各类次数；`CoverageMiss`、`Unbounded` 偏多说明发布表常常盖不住当前状态，需交 A2/A3 判断 |
| 队列过滤预算与拒绝（#819、#828） | #828 合并后：`model_lifecycle.json`：`queue_filter_ns_per_entry`（预算所用每条 CPU ns 的批均值）、`queue_filter_states_binding`（内存条目数截住单事件展开的次数）、`queue_filter_refusals`、`queue_filter_refusing_orders`（被预算拒绝的事件数（各订单增量之和，含已移除订单）与当前跟踪订单中有拒绝的订单数）、`queue_filter_evaluations`（同口径的订单过滤评估次数）、`queue_filter_refusal_rate`（= 拒绝 ÷ 评估）；已安装 Model 的 `queue_filter_budget`（`states`、`work`）；`mm-report.py` 的 `learning.trader` 同名字段 | 拒绝率读 `queue_filter_refusal_rate`（分母是实际被过滤评估的订单事件，不是全部行情事件），同时报告预算的 `states`、`work` 和每条 ns。只有拒绝率持续为正（实际瓶颈）时才实施精确状态合并、饱和尾部聚合或带完整 TV 误差的近似（收尾 §9），不以降低机会覆盖换延迟；拒绝持续出现说明 5 ms 份额或内存装不下真实展开，队列律变 Unknown、不报价，需交负责人判断；`ApplyBesidesQueueFilter` 分段没有生产者之前，份额按整个 5 ms 计 |
| 私有价格倾斜（#409，最终规范 §3 价格、§6.3） | `model_lifecycle.json` 的 `installed_fill_tilt`（已安装模型的事件律施加的 θ：`tilt` 为 [买, 卖]，单位 1/(手·tick)；`identified`；`labels` 为两侧已成熟标签数；发布、刷新、实盘决策和成交预测读的都是这一个）与 `learning.price_tilt`（`fitted`：Learner 下次发布会带的同一结构；`raw`：收缩前的 θ̂）；`control-learner.json` 的 `decision_labels.price_tilt`（`labels`、`labels_per_side`、`effective_labels`、`response_abs`、`fit.residual_variance`、`fit.between_variance`、四种平方误差）；`mm-report.py` 的 `learning.price_tilt` 和报告里的「私有价格倾斜」表 | 只记录。报告 `identified` 何时由 false 变 true、当时两侧的标签数，以及 θ 和 θ̂ 的大小与符号；`between_variance` 为 0 表示拟合已识别但收缩到公共律。没识别时 θ = 0 就是公共律，不是缺数据 |
| ws-fapi 命令往返（#821、#829） | `latency_send_to_ack_ws`（`mm-report.py` 的 `runtime.latency.latency_send_to_ack_ws`）：普通命令（Post、Amend、经济撤单）经 ws-fapi 的往返；保护撤单和处置单经 REST 的往返单列为 `latency_send_to_ack_rest`（#840） | 报告 P99 和样本数 |


| 私有回报延迟（交易所事件时间→本地接收） | `latency_private_event_to_receive_lower`、`latency_private_event_to_receive_upper`（运行日志 `operating_window` 的 `private_event_to_receive_{lower,upper}_*`）：每条私有 user-data 事件的 `E` 经当时有效的服务器时钟证明（`GET /fapi/v1/time` 的 offset 区间）放到本地单调时钟上，再与本地接收时刻相减，得到下界和上界；没有有效时钟证明时不记，不混用两个时钟 | 报告两界的 P50/P99 与样本数；上下界之差就是时钟证明的不确定度 |
| 本地时钟与交易所时钟分开 | `operating_window` 的 `server_clock_offset_lower_ms`、`server_clock_offset_upper_ms`（`server − local`，每个窗口收盘时有效的时钟证明）；`mm-report.py` 的 `runtime.server_clock_offset`；时钟检查失败与越界见 `runtime.connection_events`（`server_clock_check_failed`、`server_clock_out_of_bounds`、`halt_server_clock_offset`）。所有 `latency_*` 分段都在本地单调时钟上 | 只记录；offset 越界由现有时钟检查停止新增风险 |
| 可辨 effect（不只 ACK） | `latency_send_to_effect_lower`、`latency_send_to_effect_upper`：Post/Amend 的发送→交易所证明的生效时刻（私有订单事件的 `effective_ms` 经时钟证明放到本地时钟，`mm_core::learning::command_effect_delay_ns`）；`operating_window` 的 `effects_proven`、`effects_unproven`（拒绝、未知、无生效时刻或无时钟证明），`mm-report.py` 的 `runtime.operating_quotes` 同名字段 | 报告两界分位数和样本数，及 `effects_unproven` 占比；ACK（`latency_send_to_ack_ws`）只是回执，不当生效 |
| 有效尾误差、求解未完成率、慢混合 | 有效尾误差：已安装发布 `ReductionSummary` 的 `node_span_error_max`（时间节点的跨度误差界，含 Poisson 尾、舍入和承接输入，ε_num 由它形成）、`interpolation_error_max`；`mm-report.py` 的 `runtime.release_reduction.node_span_error_max` 与 `readings[]`。求解未完成率：`runtime.control_renewals.solves.stopped_share`（= `solves_stopped` ÷ (`solves_completed`+`solves_stopped`)）。慢混合：见「慢混合」行（#865：`ReleasedPiece.mixing` 的步数 m、不提前停止所需步数 m₀ 与 Λs，`ReductionSummary.mixing_ratio_max` = 最大 m/m₀ 等） | 只记录；`node_span_error_max` 接近动作分辨率说明正 B 常被误差吞掉，交 A2；`stopped_share` 偏高说明发布赶不上，交 A4 |
| WS 轮换与鉴权事件 | `mm-report.py` 的 `runtime.connection_events`：`command_connection_ready`/`ended`（ws-fapi 每个 epoch 开始与结束）、`command_auth_revoked`、`command_setup_refused`、`command_session_answered`（session.logon）、`command_connection_unavailable`、`command_late_answer`、`command_identity_unbooked`、`connection_rotated`（行情/私有流 24h 轮换）；断连原因见 `runlog.disconnects` | 报告次数和原因；鉴权撤销或建连被拒出现即交负责人 |
| 实际 rateLimits 读数 | 状态快照与 `operating_window` diagnostic 的 `requests.dimensions.*`：`last_window_venue_count`、`peak_window_venue_count`（交易所自己在 `X-MBX-*` 响应头和 ws-fapi 回答 `rateLimits` 里报的计数，`Usage::observed`），与预算上界 `last_window_used`/`peak_window_used` 并列；`mm-report.py` 的 `runtime.request_windows`（各维度最大计数及占容量比例） | 只记录；交易所计数与本地上界差距大说明成本表与交易所不一致，交负责人 |
| 模型退役原因与恢复耗时 | 运行日志 `model_lifecycle` 记录：退役一条带 `retired_ns`，detail 写原因（model fault；`market history resumed after an outage`——成交断档让模型退役重学；`newer publication`）；之后第一次回到 Active 的那条带 `retirement_recovery_ns`。`model_lifecycle.json` 的 `last_retirement`（`reason`、`retired_ns`、`active_again_ns`）。`mm-report.py` 的 `runtime.retirements`（逐次原因与恢复耗时、`recovery_ns_max`） | 逐次报告原因和恢复耗时；恢复期间的空档计入条件缺失/V 不适用，不算性能 |
| 库存盯市损益与 BBO 风险代理对照、成交 markout（§6.3） | `control-learner.json` 的 `exposure_comparison`（完成的诊断窗口数、Σ 库存盯市损益 Σu q₋ΔX、Σ 每窗口盯市损益平方、Σ 风险代理 Σ(u q₋ΔX)²；成交 markout 按侧 [卖, 买]：成交后第一次 BBO 变化的 `next`、窗口终点的 `end`，以及没有下一次变化的笔数）、`latest_completed_window`（`profit_rate_x`、`risk_rate_x`、`inventory_mtm_x`、`markout`）；决策标签在冻结曝光端点的 markout 见 `decision_labels.price_tilt.markout`。`mm-report.py` 的 `learning.exposure`（`risk_over_mtm_squared`、每笔 markout）与 `learning.label_markout`。窗口在下一次真实发布、模型或普通 Funding 边界结束，这些时间点都是已有结构，不另设 markout 时长 | 只记录。`risk_over_mtm_squared` 系统性偏离 1（例如 BBO 来回跳使逐次平方和远大于窗口盯市损益平方）时，只向所有者提请重新批准目标/权重，不自动改 |

**#408 测量索引。** 负责人要求的各项及私有价格倾斜，对应上表的行和 `mm-report.py` 字段：

| 测量 | `mm-report.py` 字段 | 上表行 |
|---|---|---|
| RSS | `runtime.peak_rss_bytes`（另见状态快照 `rss_window_peak_bytes`） | 资源峰值 |
| 单事件延迟 | `runtime.latency.latency_session_apply`、`latency_receive_to_commit`；`runlog.ingress_lag` | committed cut→Diff P99、队列过滤预算与拒绝 |
| 私有回报延迟 | `runtime.latency.latency_private_event_to_receive_lower`/`_upper` | 私有回报延迟 |
| 本地/交易所时钟 | `runtime.server_clock_offset`；`runtime.connection_events` 的时钟检查 | 本地时钟与交易所时钟分开 |
| 可辨 effect | `runtime.latency.latency_send_to_effect_lower`/`_upper`；`runtime.operating_quotes.effects_proven`/`effects_unproven` | 可辨 effect |
| 有效尾误差 / 求解未完成率 | `runtime.release_reduction.node_span_error_max`；`runtime.control_renewals.solves.stopped_share` | 有效尾误差、求解未完成率、慢混合 |
| WS 轮换与鉴权 | `runtime.connection_events` | WS 轮换与鉴权事件 |
| rateLimits 实际读数 | `runtime.request_windows` | 实际 rateLimits 读数 |
| 模型退役与恢复 | `runtime.retirements`；`learning.trader.last_retirement` | 模型退役原因与恢复耗时 |
| 盯市损益 vs 风险代理、markout | `learning.exposure`、`learning.label_markout` | 库存盯市损益与 BBO 风险代理对照、成交 markout |
| 决策延迟 P99 | `runtime.latency.latency_decision_cut_to_proposal`（含排队）、`latency_decision_compute`（纯计算） | committed cut→Diff P99、纯计算 |
| 刷新沿用率 | `runtime.control_renewals.release_refreshes` | 刷新沿用率 |
| 队列过滤拒绝率 | （#828 合并后）`learning.trader.queue_filter_refusal_rate`、`queue_filter_refusals`、`queue_filter_evaluations`、`queue_filter_refusing_orders`、`queue_filter_states_binding`、`queue_filter_ns_per_entry` | 队列过滤预算与拒绝 |
| 删失比例 | `learning.censoring` | 自有/外部量不可分的删失 |
| WS 往返 | `runtime.latency.latency_send_to_ack_ws` | ws-fapi 命令往返 |
| enclosure 来源 | `runtime.release_reduction.readings[].enclosure` | 奖励区间包络来源 |
| 私有价格倾斜 | `learning.price_tilt`（`installed`、`fitted`、`raw`、`status`） | 私有价格倾斜 |

### #408 目标机实测执行步骤（部署前向维护者报告用）

本节是上面清单的执行顺序：在哪里跑、跑多久、读什么、判据依据。前提不变：维护者批准部署新实例之前，不登录东京主机、不启动实例、不连交易所；任何一步都不发试探单（最终规范「A0/A4 最快相容 Binance 连接」：目标机验收与授权后的真实命令校准分开）。没有普通经营授权时，只能在 Wait/保护状态下测，这类读数记 NotVerified，不记 PASS（#408 阶段一：不得以 Wait/Unknown 冒充性能）。

**在哪里跑。** 只在东京主机上，跑批准部署的那一个新实例（Trader 内含 Learner，另有独立 Watchdog），不另起采集或记录服务。2 vCPU 突发型，内存约 1.9 GiB（最终规范 §7）。读数只用实例自己写的运行日志、状态快照、`model_lifecycle.json` 和学习状态文件；报告用 `mm-report.py RUN_DIR --out DIR --pack` 在测量结束后跑一次，只把 `DIR.tar.gz`（摘要和运行日志，不含 WAL）拷回本机分析。测量期间不反复跑报告，以免消耗 CPU 积分。

**跑多久。** 同一实例连续运行，直到下面三个条件都满足（与清单的采样范围一致）；任一条件未满足就停在 NotVerified，不延长授权、不重启实例凑样本：
1. 至少一个完整的交易所 Funding 周期（周期长度按当时合约的 `fundingIntervalHours`），并包含一次结算；
2. 至少一次后台 Model+Value 发布及其安装（`control_renewals.install_count` ≥ 1）；
3. 活跃时段与清淡时段各有覆盖；每个要报 P99 的分段至少约 100 个样本（`latency.*.records`），不足的写「样本不足」。

**分步与读数。**

| 步骤 | 何时 | 读什么 | 判据与依据 |
|---|---|---|---|
| 0. 身份绑定 | 启动时一次 | 源码 SHA、构建、配置、Model/Value 发布身份、WAL 水位（`mm-report.py` 的 `runtime.control_sha256`、`learning.trader.published_model_sha256`、`storage.core_wal_bytes`） | 缺任何一项，整份报告记 NotVerified（#408 阶段一「绑定源码/构建/配置/Model/Value/WAL」） |
| 1. 冷启动队列过滤预算 | 启动后第一次 Learner 评估起 | `model_lifecycle.json` 的 `queue_filter_ns_per_entry`、`queue_filter_share_ns`、`queue_filter_other_apply_p99_ns`，已安装 Model 的 `queue_filter_budget`；`mm-report.py` 的 `learning.trader` 同名字段 | 预算形成之前所有队列律为 Unknown、不报价（#819），这段时间计入空档原因而不是性能。`queue_filter_other_apply_p99_ns` 测到之前份额是整个 5 ms；第一个含 `latency_apply_besides_queue_filter` 样本的运行日志窗口结束后，份额应收紧为 5 ms 减该 P99（#828、#840）。报告首个预算的形成时间和收紧前后的份额 |
| 2. 稳态延迟 | 整个采样期 | `runtime.latency`：`latency_receive_to_commit`（接收→提交到 Core）、`latency_decision_cut_to_proposal`（含排队）、`latency_decision_compute`（纯计算）、`latency_session_apply`、`latency_apply_besides_queue_filter`、`latency_attempt_to_durable`（WAL），以及按协议拆开的 send→ACK：`latency_send_to_ack_ws`（Post、Amend、经济撤单，走 ws-fapi）、`latency_send_to_ack_rest`（保护撤单、处置单，走 REST）；send→可辨 effect 的两界 `latency_send_to_effect_{lower,upper}`；私有回报的交易所事件时间→本地接收两界 `latency_private_event_to_receive_{lower,upper}`，与 `runtime.server_clock_offset`（交易所时钟 offset）分开读 | committed cut→Diff P99 ≤ 5 ms（含排队）是唯一的硬判据（最终规范 §7 SLO、#408 阶段一）；其余分段单独报告分位数与样本数，不设门（§7「单独测纯计算、WAL、发送……」）。用户的 100 次只读 RTT 不证明命令延迟 |
| 3. 资源 | 整个采样期 | `runtime.peak_rss_bytes`；状态快照 `rss_window_peak_bytes`、`memory_available_bytes`、`psi_memory_*`、`host_cpu_steal_ticks`/`host_cpu_total_ticks`；`mm-deploy.sh status` 的 cgroup CPU/内存事件 | 没有 OOM、没有 cgroup 上限事件。steal 份额持续偏高时停止测量（突发型主机的 CPU 积分会被耗尽，2026-11-26 和 12-02 都发生过），记 NotVerified |
| 4. 后台发布与续发 | 至少一次发布 | `runtime.control_renewals`（`installs`、`wal_bytes_total`/`wal_bytes_max`、`solves`（含求解未完成率 `stopped_share`）、`release_refreshes`）；`runtime.release_reduction.node_span_error_max`（有效尾误差）；`runtime.retirements`（每次模型退役的原因与恢复耗时）；`model_lifecycle.json` 的 `learning.reference`、`timings`、`last_retirement` | `handovers_after_end` 为 0 或给出原因；刷新沿用率 = `Reused` ÷ 全部刷新；WAL 增长率乘以运行时长在磁盘余量之内；逐次列出退役原因与恢复耗时 |
| 4a. 公共律批量拟合 | 每次拟合 | 公共候选证据 `WarmupEvidence` 的 `fit_evaluations`、`fit_cpu_ns`、`fit_termination`（Converged / Deadline / ResourceRefused；截止为 min(到 T 剩余时间的一半, 本次窗口时长)，#877） | 只记录：每次拟合的 CPU 时间、求值次数及 Deadline 占比；Deadline 持续出现或 steal 随拟合上升时交负责人判断 |
| 5. 枚举与约化 | 整个采样期 | `scan_*` 计数、`runtime.release_reduction.readings[]`（`reduced_work_share`、`structural_error_max`、`refusals`、`enclosure`） | 只记录：约化只在实测有净收益且原方程误差在预算内时启用（§5.0）；包络主要来自一行宽奖励区间时交负责人判断 |
| 6. 覆盖、删失、拒绝 | 整个采样期 | `runtime.operating_quotes`（两个分母的可估覆盖、八类无报价原因）、`learning.censoring`、`learning.trader.queue_filter_refusals`/`queue_filter_states_binding`、`learning.fill_forecasts` | 只记录，不设固定在簿率门（#408 阶段二才看经营结果）；队列过滤拒绝持续出现、删失或 Unknown 占比偏高时，按清单各行交对应负责人 |
| 6a. 连接、限额与经营对照 | 整个采样期 | `runtime.connection_events`（ws-fapi epoch、鉴权撤销、建连被拒、24h 轮换、时钟检查）、`runtime.request_windows`（交易所报的 rateLimits 计数及占容量比例）、`runtime.operating_quotes.effects_proven`/`effects_unproven`、`learning.exposure`（库存盯市损益 vs 风险代理、成交 markout）、`learning.label_markout`、`{side}_r4_numerically_unresolved_ns` | 只记录；鉴权撤销/建连被拒、交易所计数逼近容量、风险代理系统性失真时分别交负责人或所有者 |
| 6b. 私有价格倾斜 | 上线后整个采样期 | `mm-report.py` 的 `learning.price_tilt`：`installed`（已安装模型施加的 θ、`identified`、两侧标签数）、`fitted`、`raw`；`learning.fill_forecasts.forecast.response_unknown_*` | 只记录：看 price_tilt 何时 identified（从哪次发布起 `installed.identified` 为真、当时两侧标签数）以及 θ 的大小和符号；缺响应的占比偏高时交负责人。另看工作量耗尽（#847 的 F1a，部署后按实测定）：导数因工作量耗尽而放弃后，退回的普通求解用的是同一份已耗尽的预算，多半也被拒。这时整条 corrected 预测记为 `forecast_unknown_work`，不计入 `forecast_response_unknown_work`（后者只计退回成功的）。base 预测不求导数，所以把 `learning.fill_forecasts` 的 `corrected_forecast_failures` 与 `base_forecast_failures` 对照：corrected 明显多于 base 且 `forecast_unknown_work` 随之升高，就是导数吃掉了预算，报告给负责人决定是否给导数单独的预算 |
| 7. perf（可选） | 稳态中、steal 正常时 | `timeout 30 perf record -F 99 -g -p <pid>`，每次后 `pgrep -x perf` | 不在主机上跑 `perf report`；只在某一分段 P99 超出 SLO、需要定位时才做 |

**向维护者报告。** 每一行写 PASS / FAIL / NotVerified 和对应读数（附样本数、采样时段、SHA 绑定）；只有第 2 步的 cut→Diff P99 有 PASS/FAIL，其余行为「记录」或 NotVerified。报告在部署前（本节内容）与测量后各发一次，测量后的报告附 `DIR.tar.gz`。

## 新实例一次性部署清单（新实例、新 WAL）

旧生产版本切换到 R4 按 SYSTEM_INVARIANTS §5 一次性执行。旧实例关账留档，新实例用空目录、新 Core WAL 和核对后的实际事实启动。旧 WAL、检查点、学习状态及控制快照独立留存，生产代码退役旧格式兼容读取。同版 R4 重启和 Watchdog 接管/交还从同版检查点及必要 WAL 恢复。实际资金、杠杆/保证金、经营期限及已有亏损责任按当前签署授权核对，责任或额度有任何未核清即停止放行。

下文 `OLD` 为旧实例名（以现场只读状态核实，不使用历史实例名），`NEW` 为新实例名，`SHA` 为新发布摘要，`HOST` 为目标主机 SSH 名。

### 0. 放行前提（IMPLEMENTATION_STATUS 第一阶段资格）

- [ ] main 上 M0–M5 与 #411 接管已合并，实施状态与 #485 对齐，无未验收的源码、数学及责任阻塞。#408 同版取证项已列明分母、时间窗和实际资源。
- [ ] 维护者已收到部署前报告（源码提交、发布摘要、配置差异、经营开始时刻与 T/T_g、旧实例已用额度核账及责任延续方案、旧实例经营报告状态、`fundingInfo` 观测、已知 NotVerified 项）并明确同意。通过：同意记录在 #485 或 #mm-status。
- [ ] 目标机 CPU 额度已恢复：`/proc/stat` 两次读数间 steal 接近 0，云控制台 CPU 积分余额足以覆盖预热。通过：记录读数与时间；额度不足就不启动（2026-12-03 的退出原因即额度耗尽）。

### 1. 构建与并排安装（SYSTEM_INVARIANTS §4 持久化/状态身份；deploy/README.md「当前版本的不可变发布」）

- [ ] 在干净的提交上构建（macOS 用 Zig 交叉；需 `rustup target add x86_64-unknown-linux-gnu` 与 `llvm-tools` 已装在该精确工具链下）：

  ```sh
  bash deploy/bin/mm-deploy.sh deploy "$HOST" /absolute/build-output --toolchain 1.99.1 \
    --cross-zig --target x86_64-unknown-linux-gnu --glibc-version 2.39 --target-dir /absolute/linux-target
  ```

  不带 `--switch`：发布并排装到 `/opt/mm/releases/SHA`，旧服务不受影响。通过：输出 `installed releases/SHA`；`abi.json` 的 glibc 上限 ≤ 目标机 `getconf GNU_LIBC_VERSION`（2.39 是 2026-11 审计值，部署前再读一次）。
- [ ] 发布只含清单白名单文件（`exchange-connectors`、启动/停止脚本、`mm-mkconfig.py`、`mm-mkpolicy.py`、`mm-report.py`、`mm-preflight.sh`、清单与安装器、两个 systemd 单元、`abi.json`、`build-provenance.json`）。通过：安装器的清单核验通过。

### 2. 旧实例关账（SYSTEM_INVARIANTS §5 交接顺序 1–3）

- [ ] 停止新增风险：`mm-real@OLD` 为 inactive；`mm-watchdog@OLD` 已完成应急计划（`watchdog-report.json` 无未结命令）。
- [ ] 按身份向交易所只读核对零责任。凭据只经 systemd 的 EnvironmentFile 传入，操作者不读取 env 文件：

  ```sh
  for q in positions open-orders open-algo-orders; do
    sudo systemd-run --quiet --wait --pipe -p User=mm -p EnvironmentFile=/etc/mm/OLD.env \
      /opt/mm/releases/SHA/bin/exchange-connectors --venue binance --environment live --symbol SOLUSDC \
      query "$q" --state-dir /var/lib/mm/OLD
  done
  ```

  通过：持仓 0、普通与条件挂单均为空；否则先由旧 Watchdog 或有处置授权的流程清理，不进入下一步。
- [ ] 核验旧账本（必过）：`wal-verify --wal /var/lib/mm/OLD/core.wal` 与 `wal-verify --wal /var/lib/mm/OLD/emergency/core.wal`。通过：两份 WAL 无撕裂尾、全部检查点锚点核验成功；从输出记录最新 Core 检查点的序号与链哈希、最后 WAL 序号。
- [ ] 经营报告（视关账状态）：`operating-report` 只读取含开账与关账切面的检查点（关账切面只在开始时刻不早于 T 的平仓核账中形成）。
  - 旧实例已过 T 并完成平仓核账：运行 `operating-report --config /var/lib/mm/OLD/config.json --checkpoint <含关账切面的 core.wal.ckpt*>`，记录期末净财富、已入账费用与 Funding、外部资本流和未结义务。
  - 旧实例在 T 前停止且无关账切面时，按 SYSTEM_INVARIANTS §5 独立关账留证。以上一项交易所零责任核对为准。从 `wal-verify` 记录最新 Core 检查点序号与链哈希，从 `watchdog-report.json` 与 Runlog 摘要记录末次核账的净财富、费用、Funding 和未结义务。经营报告记为 NotVerified，原因为「期内停止，未形成关账切面」。
- [ ] `sudo systemctl disable --now mm-watchdog@OLD.service mm-real@OLD.service`，再 `sudo chmod -R a-w /var/lib/mm/OLD` 留档。通过：`systemctl list-units 'mm-*@*'` 无 active 单元（同一账户与 IP 只允许一个请求作用域，`--exclusive-request-scopes`）。

### 3. 切换发布与主机预检

- [ ] `sudo bash /opt/mm/releases/SHA/bin/mm-release-install.sh --release /opt/mm/releases/SHA --switch`。通过：`current -> releases/SHA`，daemon-reload 完成，单元与发布中的模板一致。
- [ ] `sudo /opt/mm/current/bin/mm-preflight.sh --required-free-gb N`。`N` 取旧实例实测：`du -s --block-size=1G /var/lib/mm/OLD` 中 WAL、检查点与学习状态的占用（最终规范 §7 实测资源），不取经验值。通过：六项全部 PASS。
- [ ] Funding 上下限（只读公共接口，在目标机执行，不带凭据、不经 EnvironmentFile；不从开发机访问交易所）：

  ```sh
  d=$(mktemp -d)
  /opt/mm/current/bin/exchange-connectors --venue binance --environment live --symbol SOLUSDC \
    query funding-info --state-dir "$d" > "$d/funding-info.json"
  python3 -I -c 'import json,sys; e=json.load(open(sys.argv[1])); print(e["source"]["body_sha256"], [r for r in e["payload"] if r.get("symbol") == "SOLUSDC"])' "$d/funding-info.json"
  ```

  这是 `GET /fapi/v1/fundingInfo`（公共、无参数，只列出有调整的合约）。记录响应摘要、接收时间与适用的 `adjustedFundingRateCap`、`adjustedFundingRateFloor`、`fundingIntervalHours`。SOLUSDC 无条目时按 SYSTEM_INVARIANTS §2.2 核对标准 Funding 规则、实际结算日历及条件支持。证据不足的未来结算按最终规范 §5 记录价值与覆盖缺口，授权终点与未结责任继续按原期限处理。

### 4. 新实例身份、空目录与配置（SYSTEM_INVARIANTS §3；deploy/README.md「Live 实例配置」）

- [ ] 实例名 `NEW=binance-SOLUSDC-live-${SHA:0:8}`，部署身份与实例名相同；不得与任何既有 `/var/lib/mm/*` 或旧配置的 `binding.deployment` 重名。
- [ ] 建空目录并复制凭据文件（不读内容）：

  ```sh
  sudo install -d -m 0750 -o mm -g mm /var/lib/mm/NEW
  sudo install -m 0600 -o mm -g mm /etc/mm/OLD.env /etc/mm/NEW.env
  ```

- [ ] 生成策略：沿用旧配置已审的账户、资本授权、亏损锚（`loss_reference_equity_product_atoms`）、保护权益与最大亏损、杠杆/保证金、退出和经营授权，以及账户起始时间 `inception_ms`；只换部署身份、经营开始时刻、T、T_g，三个时刻均为维护者给出的绝对纳秒（T/T_g 由实际签署授权确定）：

  ```sh
  sudo python3 -I /opt/mm/current/bin/mm-mkpolicy.py --from-config /var/lib/mm/OLD/config.json \
    --deployment NEW --operating-start-not-before-ns "$START_NS" \
    --expires-ns "$T_NS" --disposal-cutoff-ns "$TG_NS" \
    --account-product-access-confirmed --command-key "$COMMAND_KEY" --out /etc/mm/NEW.policy.json
  sudo chgrp mm /etc/mm/NEW.policy.json
  ```

  `COMMAND_KEY` 由维护者声明：该账户已有获授权的 Ed25519 密钥时取 `ed25519`（优先），否则取 `hmac`（工具会打印复核提示）。工具不新建、不变更、不读取密钥。旧配置的 `risk_preference.basis` 必须是 `absolute`（或旧乘子格式，工具转成绝对 μ）；若为 `relative`，新实例的 μ 为 Unknown，系统不会报价，须先由维护者改为绝对值。

  策略不含凭据；工具拒绝相同部署身份、缺少经营授权或不满足 now ≤ 开始 < T ≤ T_g 的输入，不推导任何时间、金额或比率。

  **已用授权验收。** 从旧 WAL/检查点核对 `safety.consumed_loss`、权益锚及剩余额度。新账本初值不能证明旧额度已恢复。放行前以实际配置和 Core 恢复证明剩余额度未被扩大，或提供所有者明确签署的替代授权。旧实例金额、核账材料、差额及所有者决定写入部署前报告。

- [ ] 生成配置（签名只读查询，凭据同样经 EnvironmentFile）：

  ```sh
  sudo systemd-run --quiet --wait --pipe -p User=mm -p EnvironmentFile=/etc/mm/NEW.env \
    python3 -I /opt/mm/current/bin/mm-mkconfig.py --venue binance --symbol SOLUSDC \
    --out /var/lib/mm/NEW --live-policy /etc/mm/NEW.policy.json \
    --server-uncertainty-ms "$CLOCK_BOUND_MS" --exclusive-request-scopes
  ```

  `CLOCK_BOUND_MS` 取步骤 3 chrony 实测偏差上界。生成器核对账户的持仓模式、保证金模式、杠杆和自动追加保证金状态，与已审策略不符即拒绝；完成前已调用 `validate-execution`。通过：输出 `config.json` 路径。
- [ ] 空 WAL：`/var/lib/mm/NEW` 下没有 `core.wal`、`core.wal.ckpt*`、`trader-learning-v*.json.gz`、`emergency/`。`mm-real-run` 在 `core.wal` 不存在时不带 `--resume` 启动，Core 从交易所账户事实（`execution.recovery.inception_ms` 起）建账；Trader 的学习状态按「学习统计的持久化」第 3 种结果从新 WAL 首条记录起完整记录，`history_lost` 应为空。

### 5. 启动授权（deploy/README.md「Execution 启动授权文件」）

- [ ] 维护者批准后写 `/etc/mm/NEW.authorization.json`（root 所有、0640、组 mm）：`schema=mm-real-adaptive-authorization-v1`，`approved_by` 为维护者，`approved_at`/`expires_at` 覆盖 T_g，`config_sha256 = sha256sum /var/lib/mm/NEW/config.json`，`binary_sha256 = sha256sum /opt/mm/releases/SHA/bin/exchange-connectors`，`account_product_access_confirmed: true`，`scope` 与配置的 venue/environment/symbol/account/exit_policy 一致。通过：两个启动器的授权核验不报错（步骤 6 第一行日志）。

### 6. 启动（谁负责：负责人会话在维护者同意后执行；Trader 是唯一写者和发送者）

- [ ] `sudo systemctl enable --now mm-watchdog@NEW.service`，再 `bash deploy/bin/mm-deploy.sh start "$HOST" NEW`。Watchdog 等待主进程租约；Trader 在观察到 Watchdog 就绪、保护就绪和时钟覆盖前不增加风险（driver 的新增风险门）。
- [ ] 启动后只读核对，不重启、不调试：`mm-deploy.sh status "$HOST" NEW` 的 cgroup CPU、内存、RSS；`exchange-connectors status --socket /var/lib/mm/NEW/status.sock` 的六个区域；`model_lifecycle.json` 的 `learning`（`history_lost` 空）与 `control-learner.json` 的 `execution_law_withheld`。通过：层级到达 FeedsHealthy；模型就绪由 Trader 进程内学习决定，不设固定预热时长。
- [ ] 经营证据按 #408 与 IMPLEMENTATION_STATUS 第二阶段记录，绑定 SHA、`config_sha256`、模型身份和 WAL 水位。出现故障先停止新增风险并报告维护者，不在主机上反复重启（突发型 2 vCPU 额度会被耗尽）。

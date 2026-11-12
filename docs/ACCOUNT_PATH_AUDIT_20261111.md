# 需要账户的路径：只读审计记录（2026-11-11）

状态：调查记录，不是实现指令。对象是提交 `45c2ef4`（`integration/p4-hardening`）。五位审计员只读代码和官方文档，没有运行任何构建或测试，没有连接任何交易所的交易或行情接口，没有使用任何凭据。标为“已确认”的条目是指“代码与官方文档原文对不上”或“代码内部自相矛盾”已经读代码确认；**没有任何一条经过实网或模拟账户验证**。行号以 `45c2ef4` 为准，之后的提交可能已经移动。

怎么用这份记录：

- 每一条在修复前都要先写一个用官方文档示例原文做夹具、并且会失败的测试；写不出失败测试的条目按“未证实”处理。
- “离线无法确定的问题”一节列的是必须到实网或模拟账户上才能确认的事项。
- 模拟交易所（回环）的测试只能证明我们自己的状态机和故障处理，不是生产链路证据。

## 结论

没有账户时，下一步最值得做的是两件事，按这个顺序。第一，把官方文档示例逐字做成夹具，喂给真实的 Session、Recovery 和 account::decode。这件事便宜，产出最高：我抽查的 5 条里有 4 条确认是首连就会卡住的缺陷，全部是现有手写夹具掩盖的，用文档示例的测试很快就能让它们失败。第二，做一个协议层的回环模拟交易所，放在 exchange-connectors 内部的 #[cfg(test)]，在里面构造真实的 Driver。原因是 Driver 从来没有被任何测试构造过，唯一的构造点在 daemon.rs:1197。下单、deadman、恢复读、fencing 跨 HTTP、stop_exit 这条进程层的链路一次都没有一起跑过，而 deadman 窗口冲突（driver.rs:716-732）这类缺陷只有在进程层组合起来时才会暴露。

回环模拟测出的只是我们自己的状态机、竞态处理和故障处理是否正确，不是生产链路证据。模拟器和客户端出自同一份文档理解，格式上的误读会被双方同时复制。所以模拟器的响应必须逐字取自官方示例。实网格式最终仍需要 demo 账户确认，demo 账户要用户本人注册。

抽查结果（提交 45c2ef4，只读代码，未运行）：
(1) Kraken open_positions 快照：确认。session.rs:529 只在 feed 以 _snapshot 结尾时记录快照，session.rs:135 要求 open_positions 的快照，但按文档 open_positions 没有 _snapshot 变体。private_sequence_unanchored 也确实不在 session.rs:759-766 的清除表里。
(2) deadman 窗口：确认。driver.rs:716-732 一旦 now+maximum_admission 不早于任一健康截止时间，就 return Err。daemon.rs:469 规定 health_ttl 不超过 5000ms，driver.rs:133 要求 maximum_admission_ms 不小于 timeout_ms，示例 timeout_ms=10000。在这组参数下续期必然报错，变成致命停机。
(3) overlap 水位线：确认。auto_recovery.rs:477-483 从 state.source_sequences 取水位线，recovery.rs:66-76 再拿同一个 state 去比，private_overlap 永远不会出现；三个 complete 标志在 auto_recovery.rs:496-498 写死为 true。
(4) Binance positionRisk 缺空仓行：代码侧确认。account.rs:157-159 直接报错。v3 是否省略空仓交易对，本轮未重新核对文档。
(5) Kraken orders/status：确认。rest.rs:305-311 把 cliOrdIds 编码成 JSON 串。另外 network.rs:438 对任何 403 都触发粘性合规停机，也确认了。safety.rs:170 的 delivery_budget 检查确认存在，但是否一定超出 100ms 取决于 safety 时钟的推进方式，未实测。

## 确认或高度怀疑的缺陷

- 已确认：Kraken 私有流永远不会就绪。session.rs:529-531 只在 feed 以 _snapshot 结尾时记录快照，session.rs:135 却要求 private/open_positions 的快照，而文档中 open_positions 没有 _snapshot 变体。恢复因此卡在 auto_recovery.rs:366-368 返回 Pending，直到 driver.rs:861 报致命错误
- 已确认（代码侧）：Kraken 空 fills_snapshot 不建立锚点（session.rs:540-542），第一笔成交触发 private_sequence_unanchored，而它不在 reconcile_clears（session.rs:759-766）里，只能人工清除
- 已确认：deadman 续期与健康窗口冲突。driver.rs:716-732 在 now+maximum_admission 不早于健康截止时间时 return Err；health_ttl 上限 5000ms（daemon.rs:469），maximum_admission 不小于 timeout_ms（driver.rs:133），示例 timeout 为 10000ms。结果是致命停机，而且不先撤单（daemon.rs:1997-2016）
- 高度怀疑：safety.rs:170 要求确认时刻减请求时刻小于 delivery_budget_ms，示例为 100ms。跨洲 HTTPS 往返加轮询很可能超过这个值，engine.apply 失败，导致致命停机
- 已确认（代码侧）：Binance positionRisk 没有绑定交易对的行时报错（account.rs:157-159）；equivalent_cash 用 isolatedWallet 计算（account.rs:167），这个口径没有文档依据
- 已确认：恢复的 overlap 水位线和被检查的状态取自同一个 state（auto_recovery.rs:477-483 对比 recovery.rs:66-76），private_overlap 永远不会出现；三个 complete 标志在 auto_recovery.rs:496-498 写死为 true
- 高度怀疑：交易所侧自行撤单（deadman 触发、强平）之后，内核没有任何终态事实，Kraken 的移除消息在 private.rs:108-112 被跳过。每轮恢复都报 order_difference，进入 AccountChanged，driver.rs:868-871 把 last_recovery_ns 置 0，形成无退避的忙循环
- 已确认（代码侧）：Kraken orders/status 的 cliOrdIds 被编码为 JSON 串（rest.rs:305-311）；reconcile.rs:27-31 用了文档中不存在的 PARTIALLY_FILLED，REJECTED 被跳过
- 已确认（代码侧）：network.rs:438-441 对任何 HTTP 403 都触发粘性合规停机；Kraken sendorder 的 403（code 95）表示账户无权限，不是地域封锁
- 高度怀疑：Binance 私有流遇到 TRADE_LITE、ACCOUNT_CONFIG_UPDATE 等事件会报错（private.rs:197-199），触发 Trip，进而重连并整轮恢复（session.rs:504-510、daemon.rs:1843-1853）
- 高度怀疑：Kraken fills 的 fee_paid（官方示例为 -0.00009142857）按 money_decimals=4 解码会失败（private.rs:84-90），持仓均价在 account.rs:24-71 的整除检查也会失败
- 高度怀疑：Kraken 限速预算没有用 capability.rs:55-81 的按端点 cost，History 的独立 token 池也没有建模
- 高度怀疑：service.rs:69-73 要求 Kraken deadman 回执里 triggerTime-currentTime 恰好等于 timeout，有毫秒级差异就会致命停机
- 已确认（grep）：没有 SIGTERM/SIGINT 处理，被 kill 时不撤单、不写 Stopped

## 离线无法确定的问题

- Kraken 状态变更类 POST 的参数，实网接受 query、body 还是两者都接受；空 body 且不带 Content-Type 是否被接受（官方端点规格与 futures-rest 指南说法矛盾）
- Kraken orders/status 的 cliOrdIds 数组的实际编码方式（重复键、逗号分隔或 JSON 串）
- Kraken fills 的 seq 在快照与增量之间是否连续；open_orders 的 qty 是总量还是剩余量；fee_paid 的符号语义
- Kraken WebSocket 的 fill_id 与 history executions 的 uid 是否是同一个值；account-log 的字段和 asset 的大小写（文档页 404）
- Kraken cancelallordersafter 的真实回执里 triggerTime 是否带毫秒偏差；最大 timeout 是多少
- Kraken 的 mm+32hex（非 UUID）cliOrdId 能否被 sendorder 接受
- Binance positionRisk v3 是否省略空仓交易对；isolatedWallet 和 walletBalance 在全仓模式下的语义
- Binance TRADE_LITE 是否默认推送；ACK 响应包含哪些字段，影响 classify 能否判定为 Accepted
- 从部署主机（例如 AWS Tokyo）到交易所的实际 RTT 分布，决定 delivery_budget_ms 和 maximum_admission_ms 能否满足
- Binance 和 Kraken 的 WS 服务端是否回应客户端主动发的 ping，协议层 Ping 帧是否算作 Kraken 私有连接的保活
- demo-futures.kraken.com 曾返回 301 的原因；demo 账户的行为是否与实网一致（需要用户本人注册 demo 账户）
- 403 是否应该保留为一律合规停机：这是安全策略问题，需要统筹或用户裁决

## 模拟交易所设计

位置：crates/exchange-connectors/src/venue_double/（mod.rs、binance.rs、kraken.rs、tls.rs、script.rs），整个模块在 lib.rs 中以 #[cfg(test)] mod venue_double 引入。端到端测试写在 crates/exchange-connectors/src/driver_e2e_tests.rs（同样是 #[cfg(test)]）。不放进 tests/ 目录，因为要用的接缝都是 pub(crate)。可以复用 rest.rs:484-612 egress_tests 里的 Loopback Resolver、rcgen 证书和 RootCerts 写法，以及 stream 的 dial 闭包（stream.rs:207-244）。不依赖 crates/mm-sim/world.rs：它编译不了，而且属于物理世界和撮合层，不是协议层。

生产代码改动（只做这几处，全部 pub(crate)，生产路径的行为不变）：
1. rest.rs：新增 pub(crate) fn Client::with_agent(venue, env, agent, egress, timeout, max_body)。主机名仍取 venue.rest_host，只替换 ureq 的 Resolver 和 RootCerts。Client::new 改为调用它，并传入 network::agent_config。
2. driver.rs:142-162：Driver::with_claim 改为接收已构造好的 Client、Credentials 和一个 ClockProbe（Binance 启动时的 /fapi/v1/time 也走同一个 Client，不另建连接）。Credentials::from_env 移到 daemon.rs:1197 的调用方。
3. stream.rs:258-268：run_with_clock 改为接收 Option<Credentials> 和 listen-key 用的 Client，不在函数体内调用 from_env 和 Client::new。
4. daemon.rs：新增 pub(crate) struct VenueIo { client_factory, credentials, dial }，run_with_clock 增加 io 参数。pub fn run 和 run_claimed 固定传 VenueIo::production()，即 from_env 加 network::connect 加 webpki。
5. adapters：测试用的 registry 适配器把回环 dial 交给 stream::run_with_io。

防后门措施：
- 不新增配置字段、环境变量、CLI 参数或 cargo feature。
- 可注入的构造器只开放到 pub(crate)；能产生非 webpki 根证书或自定义 Resolver 的代码只存在于 #[cfg(test)] 模块。
- VenueIo::production 是唯一的非测试实现。
- 加一个测试：grep 或断言 main.rs 和 watchdog.rs 只调用 daemon::run 和 run_claimed。
- 加一个测试：断言非 cfg(test) 构建里不存在 with_agent 的其他调用方，可以用 #[cfg_attr(not(test), allow(dead_code))] 观察，或在 CI 里 grep。
- 注入实现内部断言 Environment::Demo，主机名仍是生产或 demo 主机名；证书由测试进程用 rcgen 现场签发，从不落盘、从不提交。
- 保留 reject_proxy_environment 和 webpki 生产路径不变。

凭据：只用 Credentials::new 构造测试里生成的假 key。Binance secret 用随机字节；Kraken secret 用随机字节的 base64（kraken_mac 会先做 base64 解码）。测试进程不调用 from_env，也不读、不设置任何 *_API_KEY；可以加一个断言，确认整个测试路径从不触达 from_env，例如给它一个 #[cfg(test)] 计数器。模拟器用同一把假 secret 验签：Binance 重算 HMAC-SHA256；Kraken 用 SHA256(postData+nonce+path) 再 HMAC-SHA512，并与请求实际携带的 query 字节比对。

模拟的端点：
- Binance REST：/fapi/v1/time、exchangeInfo、depth、premiumIndex；POST、DELETE、PUT、GET /fapi/v1/order；openOrders、allOrders、userTrades、income；/fapi/v3/account、/fapi/v3/positionRisk、accountConfig、symbolConfig、commissionRate；POST、PUT /fapi/v1/listenKey；countdownCancelAll。附带 x-mbx-used-weight 等计数头、recvWindow 和 timestamp 校验。
- Binance WS：市场流，以及 /private/ws/<listenKey> 上的 ORDER_TRADE_UPDATE、ACCOUNT_UPDATE、TRADE_LITE、ACCOUNT_CONFIG_UPDATE、listenKeyExpired。
- Kraken REST：sendorder、editorder、cancelorder、cancelallordersafter、orders/status、accounts、openpositions、openorders、tickers、history 的 orders、executions、account-log。
- Kraken WS：challenge 握手，以及 fills、open_orders、open_positions、balances 四个 feed 的快照和增量，帧形状逐字取自文档。

服务端状态：一个按脚本推进的最小订单簿和账户（挂单表、成交、持仓、钱包）。所有响应模板从 tests/fixtures/{binance,kraken}/ 中的官方示例逐字加载，只替换 id、数量、时间等变量。

第一批要跑通的场景（按顺序）：
1. emergency_only 启动：bootstrap、时钟检查、listenKey、私有就绪、首轮恢复 Recovered。先在空仓空账户上跑，它会直接撞上 positionRisk 缺行和 Kraken open_positions 两个缺陷。
2. deadman 续期：请求和回执往返、ServiceRenewed、armed；同时覆盖 deadman 窗口与 delivery_budget 的冲突。
3. 合成 release 发出 Post：下单、Accepted 回执、私有 ORDER_TRADE_UPDATE 或 fills、成交入账。
4. Cancel 和 Amend 往返，以及 Kraken qtyMode=ABSOLUTE。
5. 下单超时：Unknown、Recovery 读开放订单和历史（Binance 另有 Query::Order）、receipt 推进、解除 reconciliation_required。
6. 有持仓时 SafeExit 的 Reduce：reduceOnly IOC、对账得到 flat。
7. stop 文件：begin_shutdown、撤单、Stopped{clean}；再测 stop_exit 用的是真实 Driver，不是 ScriptedExit。
8. 进程内的 run_claimed 接管：旧 term 的 worker 在 guard 处被拒，请求不出站。

要注入的故障：
- 下单请求超时（服务端已执行或未执行两种），半截 body，连接重置，5xx。
- HTTP 451、403、429 带 Retry-After，418。
- Binance：-1021、-5022、-2011、-1008 加 503、listenKey -1125。
- Kraken：postWouldExecute、apiLimitExceeded、cancelOnly。
- 私有流断线，fills 的 seq 跳号，空的 fills_snapshot，快照中带外部成交。
- 交易所侧自行撤单，包括 deadman 触发、Kraken 的 reason 为 dead_man_switch 的移除消息。
- deadman 回执延迟超过 delivery_budget；回执里 triggerTime 带毫秒级偏差。
- 时钟偏移逼近 recvWindow。
- worker 发送途中失去租约。

## 工作项

### P1 Kraken open_positions 就绪判定：先写会失败的测试再修

- why：按文档，open_positions 没有 _snapshot 变体，private_ready 恒为 false。私有健康永远是 missing，恢复卡在 Commit 直到超时，driver 致命停机
- scope：把官方 open_positions、balances_snapshot、open_orders_snapshot、fills_snapshot 示例逐字存成夹具；写测试断言四个 feed 到齐后 private_ready() 为 true。修复办法：把 open_positions 的首帧视为快照，或者把就绪条件改为按 feed 收到首帧来判定。同时去掉 private.rs:139 里虚构的 open_positions_snapshot
- files：crates/exchange-connectors/src/session.rs:133-141,527-531; private.rs:138-140; tests/fixtures/kraken/private/*; 新测试 tests/kraken_private_ready.rs
- done_when：新测试在修复前失败、修复后通过；夹具文件注明文档 URL 和抓取日期
- depends_on：无

### P1 deadman 续期窗口与健康 TTL 和 admission 的冲突

- why：health_ttl_ms 上限为 5000（daemon.rs:469），maximum_admission_ms 不小于 timeout_ms（driver.rs:133），示例 timeout 为 10000。driver.rs:731 会 return Err，变成 driver_failure 致命停机，而且不先撤单
- scope：先写配置一致性测试：取一份能通过全部校验的 execution 配置，构造 health 快到期的状态，断言续期不会让 driver 报致命错误。修复：在 daemon validate 中校验 maximum_admission_ms、health_ttl_ms、ping_interval 之间的关系；把 driver.rs:731 改为跳过本轮续期，或先刷新健康，而不是报致命错误。另外复核 delivery_budget_ms=100 与 safety.rs:170 的时钟语义
- files：crates/exchange-connectors/src/driver.rs:699-791; daemon.rs:465-494,1997-2016; crates/mm-core/src/safety.rs:165-178; examples/*-service.json
- done_when：存在至少一份合法的 execution 示例配置，并有测试证明续期条件在稳态下可以满足；健康快到期时的续期不再导致致命停机
- depends_on：无

### P1 Binance 空仓时 positionRisk 缺行和 isolatedWallet 口径

- why：account.rs:157-159 缺行即报错，冷启动首轮恢复就停机。isolatedWallet 被当作账户现金，这个口径没有文档依据，而唯一驱动恢复的测试 bounded_recovery.rs:213 把它写进了替身
- scope：写失败测试：positionRisk 返回空数组时，decode 应得到 flat。用 /fapi/v3/account 的官方示例确定钱包口径（全仓时用 walletBalance 或 crossWalletBalance），改正 equivalent_cash 的计算，并更新 bounded_recovery 的替身
- files：crates/exchange-connectors/src/account.rs:140-185; tests/bounded_recovery.rs:200-218; tests/fixtures/binance/*
- done_when：空仓空数组的测试通过；替身数据取自官方示例；口径的依据写进注释
- depends_on：无

### P2 Kraken fills 锚点与费用精度

- why：空快照时不建立锚点，第一笔成交就锁存 private_sequence_unanchored，且无法自动清除。官方示例 fee_paid 为 -0.00009142857，按 money_decimals=4 解码必然失败。seq 是否连续没有文档保证
- scope：用官方 fills 示例做失败测试；空快照时以 0 或下一帧作为锚点；把 private_sequence_unanchored 加入 reconcile_clears；费用使用足够的精度单位，或明确的舍入规则；seq 只要求严格递增，不要求连续加 1（未核实，作为保守方案）。快照里的外部成交应过滤，不报 invalid
- files：crates/exchange-connectors/src/session.rs:533-569,759-766; private.rs:63-96,218-255; examples/kraken-service.json:34
- done_when：官方 fills 示例（seq 36、39，浮点费用）能被处理且不锁存；空快照加首笔成交不锁存
- depends_on：无

### P2 交易所侧终止的订单与恢复循环

- why：Kraken 的移除消息在 private.rs:108-112 被跳过，内核没有任何事实能把订单置为终态。每轮恢复都报 order_difference，进入 AccountChanged，driver.rs:868-871 把 last_recovery_ns 置 0，形成无退避的忙循环
- scope：写失败测试：deadman 触发撤单后，恢复应把订单置为终态并清除 issue。新增 venue 终态事实（来自 REST 历史或开放订单缺失），作为可被内核 apply 的事件；AccountChanged 加退避和次数上限，超限后 Trip 进入 SafeExit
- files：crates/mm-core/src/orders.rs, engine.rs, recovery.rs:103-110; crates/exchange-connectors/src/private.rs:97-115; auto_recovery.rs:454-507; driver.rs:842-871
- done_when：测试证明外部撤单之后一轮恢复内就收敛；持续存在的 issue 有退避，并最终有界停机
- depends_on：无

### P2 恢复 overlap 水位线与完整性标志

- why：auto_recovery.rs:477-483 的水位线取自被检查的状态本身，recovery.rs:66-76 的检查永远通过；三个 complete 标志在 auto_recovery.rs:496-498 写死为 true
- scope：写失败测试：REST 快照之后私有流尚未覆盖时，应报 private_overlap。水位线改为在 before 读取时刻记录，或使用交易所的 seq 或时间；complete 标志按分页是否读完如实填写
- files：crates/exchange-connectors/src/auto_recovery.rs:470-500; crates/mm-core/src/recovery.rs:60-80
- done_when：新测试能区分已覆盖和未覆盖两种情况
- depends_on：无

### P3 Kraken orders/status 编码与状态枚举，以及 403 分类

- why：rest.rs:305-311 用 JSON 串编码 cliOrdIds；reconcile.rs:27-31 用了文档中不存在的 PARTIALLY_FILLED；network.rs:438 把 Kraken 的 403（code 95，无权限）当成粘性合规停机
- scope：cliOrdIds 改为重复键（仍未核实，见开放问题），并在 golden 测试里固定编码；状态枚举对齐文档，REJECTED 作为终态处理；403 是否触发合规停机按交易所和响应体区分（Binance 403 是 WAF，Kraken 403 带 code 95 时只拒绝该次请求）。这一条由统筹裁决，因为它会放宽合规停机
- files：crates/exchange-connectors/src/rest.rs:300-313,440-450; reconcile.rs:20-55; network.rs:430-445
- done_when：有 golden 测试固定编码；枚举测试用官方示例；403 的行为有明确的测试和设计记录
- depends_on：403 部分需要统筹裁决

### P3 签名官方向量与完整 wire golden

- why：Binance signed_query 没有测试，官方 HMAC 示例 3c6612… 没有被用上；Kraken 只有自造向量；没有覆盖每个 Action 和交易所的完整请求 golden
- scope：抽出一个对给定串签名的内部函数，用官方示例做向量；Kraken 用官方 sample implementation 的向量交叉核对。对每个 Post、Cancel、Amend、Reduce、Deadman、Query 和交易所组合，断言 method、path、完整 query 编码、签名以及签名串与实际发送串逐字相同
- files：crates/binance-protocol/src/lib.rs:75-95; crates/exchange-connectors/src/auth.rs:61-85; execution.rs:100-270; rest.rs:365-433; 新测试 tests/wire_golden.rs
- done_when：官方向量测试通过；golden 覆盖全部 Action 和两家交易所
- depends_on：无

### P3 Binance 私有事件白名单

- why：private.rs:197-199 对未知事件报错，导致 Trip private_evidence_invalid，进而重连并整轮恢复；TRADE_LITE、ACCOUNT_CONFIG_UPDATE 都会触发这一串
- scope：用官方事件示例写测试；已知但不需要处理的事件只记录不 Trip；TRADE_LITE 按官方示例解码，或明确忽略
- files：crates/exchange-connectors/src/private.rs:143-199; session.rs:504-510; tests/binance_private_frames.rs
- done_when：每类官方事件示例都不会导致 Trip
- depends_on：无

### P4 回环接缝：生产代码注入点（pub(crate)）

- why：Driver、私有流和 REST 写死了 from_env、Client::new 和 default_registry，没有任何测试能构造 Driver
- scope：按 harness_design 第 1-5 条实现 Client::with_agent、Driver 接收 Client 和 Credentials、stream 接收凭据、daemon 的 VenueIo；生产入口只用 VenueIo::production。加入防后门断言
- files：crates/exchange-connectors/src/rest.rs:143-174; driver.rs:104-223; stream.rs:207-268; daemon.rs:846-971,1193-1207; main.rs; watchdog.rs
- done_when：现有测试全部通过；非 cfg(test) 代码只有 production 一个注入实现；新增的接缝测试能用假凭据构造 Driver
- depends_on：无（与 1-9 并行）

### P5 协议层模拟交易所：Binance

- why：在进程层第一次把下单、deadman、恢复、停机串起来跑
- scope：在 venue_double/binance.rs 实现 harness_design 列出的端点、验签和计数头，响应逐字取自官方夹具；跑通场景 1-7 和对应的故障注入
- files：crates/exchange-connectors/src/venue_double/*; driver_e2e_tests.rs; tests/fixtures/binance/*
- done_when：场景 1-7 在 cargo test 中通过（场景 1 先用来复现 work item 3 的缺陷）；测试名和文档里注明这是替身证据，不是生产证据
- depends_on：回环接缝；合成 release（见下一项）

### P5 能发出 Post 的合成测试 release

- why：仓库里的 release 只有 keep flow，maximum_market_age_ns=60e9，带 execution 会被拒绝
- scope：在测试代码中构造一个含 Action::Post 的 ReleaseBuild，identity 与 binding 一致，市场年龄不超过上限；验证它能被选中并通过风险门
- files：crates/exchange-connectors/src/venue_double/release.rs（cfg(test)）; session.rs configure_model
- done_when：内核在给定行情下产出 Work::Submit(Post)
- depends_on：无

### P6 协议层模拟交易所：Kraken，以及接管和故障

- why：Kraken 私有 challenge、四个 feed、history 恢复从未被驱动过；run_claimed 下的 fencing 跨 HTTP 也没有测过
- scope：在 venue_double/kraken.rs 实现端点和 WS feed；跑通场景 1-8；注入故障清单中 Kraken 的部分以及租约丢失
- files：crates/exchange-connectors/src/venue_double/kraken.rs; driver_e2e_tests.rs; tests/fixtures/kraken/*
- done_when：场景 1-8 通过；旧 term 的请求在模拟器端计数为 0
- depends_on：回环接缝；Binance 模拟器的公共骨架

### P7 SIGTERM/SIGINT 进入受控停机

- why：代码里没有信号处理，systemd stop 会直接结束进程，不撤单、不写 Stopped，违反设计 15.7 和 OPERATIONS 的要求
- scope：信号置位后走与 stop 文件相同的停机路径；在回环模拟器上测从信号到 Stopped{clean}
- files：crates/exchange-connectors/src/daemon.rs:1419-1459; main.rs
- done_when：回环测试中发送信号后，挂单被撤销，并写入 Stopped
- depends_on：Binance 模拟器

## 五位审计员的逐条发现

### 审计员摘要

在 45c2ef4 上，已有的回环 TLS 测试只覆盖公开 WebSocket 流（固定的 localhost 证书，经 dial/snapshot 闭包注入）和单次 REST 响应（crate 内 egress_tests，用 rcgen 为生产主机名签证书，配合自定义 ureq Resolver 和 RootCerts）。私有流、Driver 调度、下单撤单的 HTTP 往返、deadman、恢复这些路径从来没跑过：Driver 在任何测试里都没有被构造过。主要障碍是三处写死：Credentials::from_env（stream.rs:265、driver.rs:142）、Client::new 固定使用系统 DNS 和 webpki 根证书（rest.rs:153-174、network.rs:259-273）、daemon::run 固定使用 default_registry，而可注入的 run_with* 都是 pub(crate)。主机名是 &'static str，代理变量会被拒绝，所以不改代码就无法把流量引到本机，这一点反而防误用。假凭据可行：Binance 的 secret 可以是任意非空字节；Kraken 的 secret 必须是合法 base64。没有模型时 execution 只能以 emergency_only 运行，只保护不报价；仓库里没有会发出 Post 的合成 release，现有示例只有 keep flow，且 60 s 市场年龄在 execution 下会被拒。mm-sim/world.rs 是不可编译的物理世界和撮合层，不是协议层模拟交易所。结论：做协议层模拟器的生产改动可以收敛为 pub(crate) 范围内的四五处注入（Client 的 agent、Driver 接收 Client 和凭据、stream 接收凭据和 listen-key 用的 Client、daemon 注入 VenueIo），约 200-400 行。模拟器本身每个交易所约 2-4 周（估算）。最大风险是模拟器和客户端出自同一份文档理解、互相确认格式误读，需要把官方示例逐字用作服务端输出来缓解。

- **[coverage-gap] 现有回环 TLS 测试（WebSocket）**
  - 现状：tests/binance_stream_loopback.rs:48-118、public_stream_loopback.rs:43-90、stream_reconnect_budget.rs:71-135 都在 127.0.0.1:0 上起 rustls ServerConfig 加 tungstenite::accept_hdr。证书用的是已提交的固定证书 tests/fixtures/tls/localhost.cert.der / localhost.key.der（SAN 为 localhost），不是现场用 rcgen 生成。客户端侧自建 RootCertStore 只放这张证书（binance_stream_loopback.rs:53-60），再通过 run_with_io / run_with_clock 的 dial 闭包调用 network::connect_at("localhost", path, address, client_cfg, ...)（binance_stream_loopback.rs:152-162）。REST 深度快照由 snapshot 闭包直接返回伪造的 rest::Response（:163-177），不走 HTTP。
  - 覆盖：Binance 和 Kraken 的公开流会话、重连预算、24 小时轮换（用注入的 Clock）
  - 缺口：这几个测试都是 private:false。Binance 私有流在 stream.rs:350 调用 client.binance_listen_key，走的是不可注入的真实 REST agent；dial 闭包管不到它。Kraken 私有流只需要 dial 和凭据，机制上可以接回环，但没有任何测试这样做过。
  - 依据：stream.rs:207-219（run_with_io）、232-244（run_with_clock 签名）、258-268（Client::new 与 Credentials::from_env 写死在函数体里）、346-372（listen key）
- **[coverage-gap] 现有回环 TLS 测试（REST）**
  - 现状：rest.rs:484-612 的 egress_tests 模块在 crate 内部：用 rcgen::generate_simple_self_signed 为生产主机名（如 demo-fapi.binance.com）签证书，用自定义 ureq Resolver（Loopback，:497-511）把任何主机解析到 127.0.0.1，用 RootCerts::from([该证书]) 替换信任根，再用 ureq::Agent::with_parts 直接构造带私有字段的 Client（:594-606）。主机名保持生产值，只替换解析和信任根。network.rs:603 和 tests/egress_halt.rs:12 也用 rcgen 生成 localhost 证书。
  - 覆盖：451/403 halt、429/418 与 Retry-After、x-mbx 计数头、签名请求不泄露 key、listen key 遭拒后 halt、/fapi/v1/time 不签名
  - 缺口：Client 的字段 agent、egress、timeout、maximum_body 都是私有的（rest.rs:143-151），公开构造只有 Client::new，而它固定使用 network::agent_config（network.rs:259-273：系统 DNS，webpki 根证书）。所以这个办法只能在 crate 内的 #[cfg(test)] 中使用，tests/ 下的集成测试和 serve 都用不上。服务端每个连接只回一个响应就 close（rest.rs:565-573），没有路由、没有请求体解析，也没有状态。
  - 依据：rest.rs:153-174、521-612；network.rs:259-273
- **[coverage-gap] 可注入点：daemon::serve 入口**
  - 现状：公开入口 daemon::run(config, resume, duration)（daemon.rs:846）固定使用 registry::default_registry()（:860）。可以注入 registry、退出动作和墙钟的 run_with / run_with_exit / run_with_clock（:864、947、966）都是 pub(crate)。main.rs:364-385 的 Serve 只调用 daemon::run。watchdog.rs:115 调用 daemon::run_claimed，同样用默认 registry。
  - 覆盖：daemon.rs 的 crate 内测试（Scripted、Flooding 两种适配器）和 daemon_throughput.rs，全部 private:false 且不带 execution
  - 缺口：能注入的只有流适配器（AdapterRegistry::register 是 pub，registry.rs:24-30），REST 和凭据注入不了。真实 Kraken/Binance 适配器内部调用 stream::run → network::connect（adapters/binance.rs:27、kraken.rs:27；network.rs:76-116，固定 443 端口、系统 DNS、webpki 根证书）。要接回环，只能另写一个测试适配器，在里面调用 run_with_io 并传入回环 dial。
  - 依据：daemon.rs:846-871、1193-1207、1230-1268；registry.rs:73-78
- **[coverage-gap] 可注入点：Driver 构造（凭据、REST、时钟检查、fencing）**
  - 现状：Driver::new / with_claim（driver.rs:104-223）在内部调用 Credentials::from_env(binding.venue)（:142）和 Client::new（:143-148）。如果是 Binance，构造时就向 rest_host 同步发一次 GET /fapi/v1/time 并校验时钟偏差（:153-162）。authority 是 config.authority 路径上的租约文件：不存在就 Authority::create(path, clock_epoch, max_bytes)，存在就 open（:174-178）；然后用 CLOCK_MONOTONIC 采样 acquire(owner, sample, lease_ms) 拿到 term（:191-200）；有 claimed（watchdog）时则 guard 已有 term。约束条件是 lease_ms > 3×maximum_admission_ms，且 maximum_admission_ms ≥ timeout_ms（:131-141）。Driver 持有的 Client 被 AsyncDispatch::start（execution.rs:540、driver.rs:531）、deadman（service.rs:20-50，Binance POST /fapi/v1/countdownCancelAll，Kraken /derivatives/api/v3/cancelallordersafter）、自动恢复的全部查询（auto_recovery.rs:209-335）共用。
  - 覆盖：没有。仓库里唯一构造 Driver 的地方是 daemon.rs:1197。daemon 测试里的 execution 只校验配置会被拒绝（daemon.rs 约 2444-2530）；execution_outcome_tests.rs:381 是直接手搓 AsyncDispatch 结构，接一个假 channel，不经过 HTTP。
  - 缺口：Driver 的调度循环、bootstrap、deadman 续期、恢复轮次、下单撤单的 HTTP 往返，在任何测试里都没有真正跑过一次。fencing 本身不依赖网络，用 tempdir 就能初始化，不是障碍；真正的障碍是凭据和 Client 写死在函数体里。
  - 依据：driver.rs:122-223；grep 'Driver::\|with_claim' 只命中 daemon.rs:1197
- **[coverage-gap] 硬编码的生产主机名和出口限制**
  - 现状：REST 主机在 lib.rs:46-51（futures.kraken.com、demo-futures.kraken.com、fapi.binance.com、demo-fapi.binance.com），WS 主机在 lib.rs:104-107（含 fstream/demo-fstream.binance.com）。network::public_get 有一份主机白名单（network.rs:221-234）。rest.rs:181 和 386 每次请求都用 venue.rest_host 拼 https URL。network::reject_proxy_environment（network.rs:286-294）发现任何 *_PROXY 变量就拒绝启动。
  - 覆盖：egress_proxy_env.rs、rest.rs egress_tests
  - 缺口：测试没法通过配置、环境变量或代理把流量引到本机：主机名是 &'static str，信任根是 webpki-roots，代理会被拒绝；改 /etc/hosts 也没用，因为本机证书过不了 webpki 根。这一点对防误用是好事；代价是做回环模拟必须改代码，在解析和信任根这一层注入。
  - 依据：lib.rs:46-51、104-107；network.rs:62-73、221-234、286-294
- **[coverage-gap] 凭据：假 key 与读环境变量**
  - 现状：Credentials::new(key, secret) 是 pub（auth.rs:12-17），只要求 key 非空且全是可打印 ASCII、secret 非空。Binance 签名 binance_protocol::signed_query（binance-protocol/src/lib.rs:75-95）是 HMAC-SHA256 输出小写 hex，任意非空字节都能当 secret。Kraken 的 kraken_mac（auth.rs:61-71）会先把 secret 做 base64 解码，解码失败或解码后为空就报错，所以假 secret 必须是合法 base64。rest.rs:613-615 已经在用 Credentials::new("test-key", b"test-secret")。
  - 覆盖：rest.rs egress_tests、service.rs:619
  - 缺口：生产路径里取凭据的三处都写死为 from_env：stream.rs:265（私有流）、driver.rs:142、main.rs:405。测试要走这些路径只能 std::env::set_var(BINANCE_API_KEY/SECRET)，而这在 edition 2024 下是 unsafe，又是进程全局的，必须单独一个测试二进制（参照 egress_proxy_env.rs:1 的做法）。不读任何真实环境变量的前提是：把凭据作为参数传入。
  - 依据：auth.rs:12-25、61-71；stream.rs:264-268；driver.rs:142
- **[coverage-gap] model_release：没有模型时会怎样、要什么样的 release 才会报价**
  - 现状：daemon.rs:1090-1096 规定：有 execution 时必须 private=true，并且要么 emergency_only=true，要么有 model_release。validate_execution_freshness（daemon.rs:478-494）在非 emergency_only 时要求 release 的 maximum_market_age_ns 存在且不超过 MAXIMUM_EXECUTION_MARKET_AGE_NS（:465）。emergency_only=true 时 daemon 不调用 tick_model（:1979-1983），恢复按应急策略走（driver.rs:824），而且只要有 Post/Amend 处于 Prepared 就直接报错（driver.rs:887-899）。也就是说没有模型时只做保护：撤单、reduce、deadman、对账，不报价。生成命令是 BuildRelease --input --output（main.rs:50-55、279-283），走 ReleaseBuild::build；另有 VerifyRelease。
  - 覆盖：model_reactor.rs 和 model_liveness.rs 在内存里用 examples/observed-local-model.json 构造 ReleaseBuild，只测摄取和健康；daemon.rs:2514-2519 断言 release-build-kraken.json 的 60 s 市场年龄在 execution 下会被拒绝
  - 缺口：仓库里没有任何会发出报价的合成 release。examples/release-build-kraken.json 和 observed-local-model.json 都只有一个 flow，即 keep，plan.commands 为空，而且 maximum_market_age_ns=60e9，带 execution 会被拒。要让它真的发出 Post，需要：identity 和 contract 与 binding 一致（session.rs 的 configure_model 会校验 identity）；某个 flow 的 plan 含 Action::Post（joint/control.rs:17-49，价格和手数是绝对的 tick 和 lot 值）；被 QVI 选中；通过风险门；maximum_market_age_ns 不超过上限。这样的 release 能否被选中并过风险门，未核实。
  - 依据：daemon.rs:465-494、1090-1096、1979-1983；driver.rs:824、887-899；examples/release-build-kraken.json（flows 只有 keep）
- **[coverage-gap] 启动和时间相关的实际耗时**
  - 现状：bootstrap::prepare（bootstrap.rs:25-60）把当前所有计数窗口按 used=capacity 记满，然后等窗口排空。examples/binance-service.json 里 core.requests.budget.limits.account.window_ms=60000。Driver 内部多处直接调用 SystemTime::now（driver.rs:361、603、999）。listen key 每 30 分钟续期（stream.rs:140），Binance 连接 23.5 小时轮换（stream.rs:137）。
  - 覆盖：stream 层的 Clock 注入只覆盖流 worker；daemon run_with_clock 只注入墙钟
  - 缺口：端到端测试是实时运行的：启动至少要等一个预算窗口（测试配置可以把 window_ms 调小），listen key 续期、24 小时轮换、deadman 倒计时这些在 serve 层没法加速，除非再给 Driver 注入时钟。
  - 依据：bootstrap.rs:25-60；driver.rs:361、603、999；stream.rs:137-140
- **[minor] crates/mm-sim/src/world.rs 的定位**
  - 现状：317 行，由提交 18897e4 引入。它是 Market World Generator：MarketView（聚合 L2）、TrackedOrder（区分自己和外部的订单）、World（撮合引擎、成交带、外部量），提供 post_external、post_own、cancel、consume、queue_ahead、apply(Event)。依赖的 crate::{Budget, Event, EventKind, SimTime, matching::*} 都没有提交。根 Cargo.toml 注释说明它不是 workspace 成员（缺 Cargo.toml 和 lib.rs），所以无法编译。
  - 覆盖：没有（不可编译）
  - 缺口：它对应最终设计里 Synthetic Exchange 的物理世界和撮合层（FINAL_SYSTEM_DESIGN.md:709-717 的 Market World Generator 和 Simulated Matching Engine），用于经济和模型研究。它不是协议层的模拟交易所：没有 HTTP、WS、签名、listenKey、错误码、限速头、deadman，也没有 Venue Feed Emulator 和 Network & Delivery Simulator。将来可以给协议模拟器提供撮合内核，但两者是两回事，协议模拟器不应依赖它的完成度。
  - 依据：crates/mm-sim/src/world.rs:1-12、41-51、61-281；Cargo.toml:2-5；FINAL_SYSTEM_DESIGN.md:699-719
- **[coverage-gap] 判断：协议层回环模拟交易所需要的生产改动**
  - 现状：已有两个可复用的办法：rest.rs egress_tests 的生产主机名加自定义 Resolver 和 RootCerts，以及 stream 的 dial / snapshot 闭包。daemon 已经有 pub(crate) 的 run_with_clock 和 registry 注入。
  - 覆盖：不适用
  - 缺口：最小改动建议：(1) 新增一个 pub(crate) 的 VenueIo 注入对象，或在 run_with_clock 上加参数，提供 Client 工厂、凭据和 WS dial。生产路径 daemon::run 和 run_claimed 传入 Production 实现，行为不变。(2) Client 加一个 pub(crate) 的 with_agent 构造器（只替换 ureq Resolver 和 RootCerts，主机名仍取 rest_host）。(3) Driver::with_claim 改为接收已构造好的 Client 和 Credentials，from_env 移到调用方（daemon.rs:1197 附近）。(4) stream::run_with_clock 改为接收 Option<Credentials> 和用于 listen key 的 Client，不在函数体里 from_env 和 Client::new（stream.rs:258-268）。(5) 适配器或测试适配器把 dial 交给 run_with_io。防后门：注入只开放到 pub(crate)，端到端测试写在 crate 内的 #[cfg(test)] 模块；不加配置字段、环境变量或公开的 feature；注入实现里断言 Environment::Demo；证书由测试进程用 rcgen 现场签发。代价是 tests/ 下的集成测试和独立进程的 watchdog 接管测不到，只能测进程内的 run_claimed。工作量粗估：生产管线改动约 200-400 行，1-2 天。单个交易所的模拟器约 3-5 千行，2-4 周，涵盖：Binance REST 的下单、撤单、改单、查单（/fapi/v1/order 及各种查询）、/fapi/v3/account、positionRisk、accountConfig、symbolConfig、commissionRate、exchangeInfo、depth、premiumIndex、time、listenKey、countdownCancelAll，验签和 recvWindow，x-mbx 计数头，429/418/-1003/-1015；用户数据流的 ORDER_TRADE_UPDATE、ACCOUNT_UPDATE、listenKeyExpired；市场流；按脚本注入超时、5xx、乱序、重复成交、断线。Kraken 是同等量级（challenge 签名、四个私有 feed、sendorder/editorder/cancelorder、orders/status、cancelallordersafter）。以上都是估算，未核实。最大技术风险：模拟器和客户端出自同一份对官方文档的理解，格式上的误读会被双方同时复制，测试会自我确认，所以它验证的是状态机、恢复和竞态处理，证明不了线上格式正确。缓解办法是服务端响应和推送一律逐字取自官方文档示例（tests/fixtures/binance、kraken），不由客户端代码反推。次要风险：network::process_egress 和 halt 是进程全局状态；ureq 连接池和超时与故障注入的交互（超时只会落到“mutation outcome unknown”，rest.rs:443-444）；实时等待使测试又慢又容易抖动。
  - 依据：rest.rs:497-511、577-606；stream.rs:207-268；driver.rs:142-162；daemon.rs:846-871、1197；lib.rs:46-51

未核实：
- 未运行 cargo：上述测试现在是否通过、管线改动后能否编译，都未核实
- 含 Action::Post 的合成 release 能否被 QVI 选中并通过风险门，未核实
- bootstrap 排空等待的实际时长，以及缩小 window_ms 后其他校验是否放行，未核实
- session.rs 的 configure_model 对 release 的全部校验项只看了 identity 和 resume 两项，其余未核实
- Kraken 私有流用 run_with_io 接回环时能否完整走通 challenge 和四个 feed，未实测
- 工作量（200-400 行改动、每个交易所 2-4 周）是估算，未核实
- 本轮没有访问 developers.binance.com 和 docs.kraken.com，线上格式没有对照文档重新核对

### 审计员摘要

结论（提交 45c2ef4，只读，未运行 cargo）：

一、生产下单链实际走的是哪条
daemon.rs:1197 Driver::with_claim → driver.rs:567 tick_with_ingress → 对 Work::Submit / 应急命令调用 execution.rs:540 AsyncDispatch::start（里面依次做：prepare 构造参数、engine.take_command 写 Attempt、fencing guard、order-write 线程、send_if_permitted、rest.rs:365 Client::request 签名并发出）→ execution.rs:680 AsyncDispatch::poll → record_usage → outcome.rs:141 classify → settle → Event::Receipt、Timeout 或 ReduceRefused。结果为未知时，命令会被标成 Unknown 并挂上 reconciliation_required 闸门。之后由 driver.rs:815 的 auto_recovery::Recovery::step 做全量恢复（开放订单、历史，Binance 另加 Query::Order 单查），在 Commit 阶段调 reconcile::receipt 推进状态。私有流只产出 Fill，不会结束 Unknown（private.rs:273）。
另有一条同步路径：session.rs:831 Session::step → execution::dispatch → mm_core::handoff::dispatch，以及 service::renew_deadman / query / history_page。全仓库没有任何代码调用它们，测试也没有。

二、每一段由什么测试覆盖、是真实代码还是替身
- 内核产生命令、Attempt 准入（engine.rs:2414，含风险、fee gate、safety armed、预算 reserve/begin_attempt）、SafeExit 计划：mm-core/tests/safe_exit.rs 共 44 个测试，直接对内核 apply 事件，是真实内核代码。
- prepare 构造参数：connectors.rs 中的 post_mapping_converts_ticks_lots_and_preserves_post_only、cancel_targets_stable_order_identity、kraken_amend_uses_absolute_total_not_default_remaining、unsupported_reduce_and_changed_intent_are_rejected。用的是手工构造的 State，而且只断言部分字段。
- 签名：Kraken 只有 connectors.rs:167 一个测试，比对的是“independent python vector”，不是官方向量。Binance 的 binance_protocol::signed_query 没有任何测试。
- REST 发送：rest.rs egress_tests 用 loopback TLS 加自定义 resolver，跑的是真实 Client::request。但只覆盖 GET 查询、451/403 halt、429/418、计数头和 server time；被测的 POST 只有一条，而且在 halt 之后被本地拒绝，没有一笔已签名的下单、撤单或改单真正到达 loopback 并被检查过。
- outcome.rs 判定：outcome.rs 的 kraken_rules、binance_rules 两个测试，用手工构造的 Response。
- AsyncDispatch::poll 到内核：execution_outcome_tests.rs 约 17 个测试。用 struct 字面量直接构造 AsyncDispatch，再往 channel 里注入 Result<Response>，完全绕过了 start（prepare、take_command 之外的 fencing、worker、send）。
- send_if_permitted：execution.rs:785 一个单元测试。
- 未知后的查询与恢复：bounded_recovery.rs 用合成的 Io（Venue0），只有 Binance，没有任何 Unknown 命令，也没有 Query::Order。lookup_candidates 和 attribute_known_trades 有单元测试。reconcile::receipt 在 Commit 阶段解决 Unknown 的这一步，没有测试走到。
- deadman：service::deadman_request 和 validate_deadman_response 有测试，Binance 用的是官方示例（binance_rules.rs:186）。Driver 里 protection 那一路（AsyncReads::poll 带 WriteAuthority）没有测试执行到。

三、核心缺口
没有任何测试构造过 Driver（with_claim 需要 Credentials::from_env、真实主机，Binance 还要先发一次 GET /fapi/v1/time），也没有任何示例配置带 execution 段。因此“服务进程 + 网络收发”这一层的下单、撤单、改单、减仓、deadman、恢复读，一次都没有一起跑过。

四、请求参数与官方文档的对照
本轮我用 WebFetch 读了官方文档，对照结果如下：
- Kraken sendorder、editorder（qtyMode=ABSOLUTE 确实存在，默认 RELATIVE）、Binance New Order 和 Modify 的字段名与取值，与代码一致。
- 仓库里没有任何测试拿完整请求（method、path、全部参数、编码后的 URL、签名）去对照官方示例。
- Binance 官方 HMAC 示例（签名 3c6612…）没有被用作测试向量。
- Kraken orders/status 的 cliOrdIds 被编码成 JSON 字符串，与文档写的数组参数不一致。

五、不需要账户还能做的验证
1. 给 Client 加测试用的 resolver 和根证书注入，复用 rest.rs 里的 Edge 写一个 venue double，让带 execution 配置的 daemon 或 Driver 对着 loopback 跑完 下单 → 响应 → 判定 → 恢复 全链。
2. 对每个 Action × 交易所 做完整的 wire golden 测试，对照文档参数表。
3. 把 Binance 官方 HMAC 示例做成测试向量；Kraken 用第三方 SDK 的向量做交叉核对。
4. 用 loopback 把 451、超时、半截 body、-1021、-5022、postWouldExecute 等故障灌进真实进程，满足 EXECUTION_SAFETY_ACCEPTANCE.md:31 对 loopback 层结果的要求。

- **[coverage-gap] 服务进程层下单链（Driver → AsyncDispatch::start → Client::request）**
  - 现状：driver.rs:946 / driver.rs:531 调用 execution.rs:540 AsyncDispatch::start。start 依次做 prepare、take_command(Attempt)、authority.guard，然后启动 order-write 线程；线程里重新执行 Authority::open + guard，再经 send_if_permitted 调 client.request。
  - 覆盖：没有测试。全仓库调用 Driver::with_claim 的只有 daemon.rs:1197；examples/*.json 都没有 execution 段；没有测试设置 *_API_KEY。execution_outcome_tests.rs:381 用 struct 字面量构造 AsyncDispatch，再往 channel 注入结果，绕过了 start。
  - 缺口：start 内部的这些检查从未执行过：timestamp 与 accounting 区间的校验、health deadline 取最小值、预先 guard、worker 线程里重新打开 authority 文件、permit 撤销、spawn 失败转 Timeout。它们与真实 HTTP 收发也从未一起跑过。Driver::tick 里 timestamp 取本地墙钟（driver.rs:602）、server_uncertainty 区间、bootstrap、续租这些在进程层的组合同样没跑过。
  - 依据：grep 'Driver::new|with_claim(' 只命中 driver.rs 和 daemon.rs:1197；grep 'AsyncDispatch' 在 tests 里只命中 execution_outcome_tests.rs:381 的字面量构造；Driver::with_claim 在 driver.rs:142 调 Credentials::from_env，在 driver.rs:155 对 Binance 发真实的 binance_clock_offset 请求。
- **[coverage-gap] REST 层 loopback 覆盖**
  - 现状：rest.rs:485 egress_tests 用自签证书、Loopback resolver 和真实 rustls 服务端，记录每个请求的请求头。
  - 覆盖：rest.rs 中的这些测试：rest_451_and_403_halt_persist_and_stop_all_further_requests、signed_request_denied_by_the_edge_records_no_key_or_signature（只断言出现 GET /fapi/v3/account? 和 signature=）、rate_limit_and_ordinary_errors_are_returned_without_halting、binance_usage_headers_are_kept_by_name_and_window、server_time_is_one_public_unsigned_request。
  - 缺口：没有一笔 POST/DELETE/PUT 下单、撤单、改单，或 deadman 请求，真正到达 loopback 并被检查 method、path、完整 query、timestamp/recvWindow、签名可复核性和请求头（X-MBX-APIKEY / APIKey + Authent）。唯一的 POST（cancelallorders）是在 halt 之后被本地拒绝的。这套 harness 是 cfg(test) 私有的（Client 字段私有），集成测试和 daemon 用不了。
  - 依据：rest.rs:595-606 直接写 Client 私有字段；rest.rs:651-659 的 POST 在 egress.check 就失败；network.rs 没有面向非测试代码的 resolver 或根证书注入点。
- **[minor] 同步发送路径是死代码**
  - 现状：session.rs:831 Session::step → execution.rs:331 dispatch → mm-core handoff.rs:40 dispatch，以及 service.rs:88 renew_deadman、service.rs:229 query、service.rs:272 history_page。
  - 覆盖：没有调用者，生产代码和测试都没有（grep '.step(' / 'renew_deadman' / 'service::query(' 均无命中）。
  - 缺口：这条路径在发送前会重查 halted、book、safety armed（handoff.rs:80-101），AsyncDispatch::start 没有这一步，它依赖 Attempt 事件里的检查（engine.rs:2440-2463）。两套逻辑并存，只有一套被使用，审计和测试容易对错对象。另外，内核 Work::Submit 有可能被误认为经过了 handoff::dispatch 的二次门槛。
  - 依据：execution.rs:387 是 handoff::dispatch 唯一的调用点；session.rs:863 是 execution::dispatch 唯一的调用点；Session::step 无调用。
- **[coverage-gap] Binance 签名没有官方向量测试**
  - 现状：binance-protocol/src/lib.rs:75 signed_query：按 BTreeMap 排序、按 RFC3986 编码、HMAC-SHA256 输出 hex，把 &signature= 拼在末尾；rest.rs:376-382 在其前面插入 timestamp 和 recvWindow=5000。
  - 覆盖：没有测试。grep signed_query 只有定义和 rest.rs:379 的调用。
  - 缺口：官方 general-info 给了 HMAC 示例：secret 为 2b5eb11e…4d9，查询串 symbol=BTCUSDT&side=BUY&type=LIMIT&timeInForce=GTC&quantity=1&price=9000&recvWindow=5000&timestamp=1591702613943，签名为 3c661234138461fcc7a7d8746c6558c9842d4e10870d2ecbedf7777cad694af9。仓库没有用它做测试向量。因为 BTreeMap 会重排参数，需要一个“对给定串签名”的内部函数，或者独立 HMAC 复核，才能对上这个示例。
  - 依据：本轮 WebFetch 读取了 developers.binance.com/docs/derivatives/usds-margined-futures/general-info，示例 1 与示例 2 的签名均为 3c6612…；仓库内 grep '3c661234' 无结果。
- **[coverage-gap] Kraken Authent 只有自造向量**
  - 现状：auth.rs:68 kraken_signature：SHA256(编码后的 postData + nonce(空) + 去掉 /derivatives 的 path)，用 base64 解码后的 secret 做 HMAC-SHA512，再 base64 编码。
  - 覆盖：connectors.rs:167 kraken_signature_matches_independent_python_vector，向量由仓库自己生成。
  - 缺口：Kraken 指南（docs.kraken.com/api/docs/guides/futures-rest）没有给出带结果值的 Authent 示例。文档说新方法对“url-encoded”的 postData 取哈希，旧方法对解码后的取，两种暂时都接受。代码用的是编码形式，nonce 为空串。这两点都没有对照过第三方官方 SDK 的向量，也没有在 loopback 里与请求实际传输的字节对比过（Authent 必须与真正发出的 query 完全一致）。
  - 依据：auth.rs:66-75；rest.rs:399-408 用同一个 encoded 字符串拼 URL 并签名。这能保证签名对象与发出的 URL 是同一串，但这一点没有被测试断言过。
- **[coverage-gap] prepare 参数构造（逐字段）**
  - 现状：execution.rs:100 prepare 和 :266 order_fields。Binance：Post 发 POST /fapi/v1/order，参数为 newClientOrderId、type=LIMIT、timeInForce=GTX、symbol、side、quantity、price；Cancel 发 DELETE /fapi/v1/order，参数为 symbol、origClientOrderId；Amend 发 PUT /fapi/v1/order，参数为 origClientOrderId、symbol、side、quantity、price；Reduce 发 LIMIT+IOC 或 MARKET，带 reduceOnly=true。Kraken：Post 发 sendorder，orderType=post；Amend 发 editorder，参数 size、limitPrice、qtyMode=ABSOLUTE；Reduce 用 ioc 或 mkt，带 reduceOnly=true；Cancel 发 cancelorder，参数 cliOrdId。
  - 覆盖：connectors.rs:312/340/365/394，只断言少数字段（例如 post 只看 orderType、size、limitPrice，或 timeInForce、quantity、price）；没有测试覆盖 Reduce 成功时的映射，也没有覆盖 Binance Amend。
  - 缺口：没有“完整参数表 + method + path + 编码后 URL”的 golden 测试，也没有测试与官方参数表或示例逐项对照。本轮对照文档的结果：Kraken send-order 的 orderType 取值 post/ioc/mkt、cliOrdId 不超过 100、reduceOnly 为布尔；edit-order 的 qtyMode 为 ABSOLUTE 或 RELATIVE（默认 RELATIVE）。Binance New Order 中 LIMIT 必须带 timeInForce、quantity、price；positionSide 默认 BOTH；reduceOnly 在对冲模式下不可发；newClientOrderId 须匹配 ^[\.A-Z\:/a-z0-9_-]{1,36}$（我们是 34 位）；newOrderRespType 默认 ACK。字段名都一致，但这些都是人工核对，没有固化成测试。
  - 依据：execution.rs:125-259；connectors.rs:328-336、389-391。
- **[likely-bug] Kraken 订单状态查询参数编码**
  - 现状：rest.rs:305-311：Query::Order 在 Kraken 上发 POST /derivatives/api/v3/orders/status，cliOrdIds 的值是 serde_json::to_string(&[id])，也就是字面量 ["mm…"]，经 form 编码后放进 query。
  - 覆盖：没有测试。生产恢复中 lookup_candidates 对 Kraken 直接返回空（auto_recovery.rs:661），所以只有 main.rs:402-414 的 query 诊断命令会用到它。
  - 缺口：官方 get-order-status 文档写的是 orderIds / cliOrdIds 为字符串数组，放在 query 里，没有说明数组怎么编码，按 OpenAPI 默认是重复键。JSON 字符串形式很可能不被接受，或者被当成一个奇怪的 id。好在它不在自动恢复路径上。
  - 依据：rest.rs:306-310；本轮 WebFetch 读取了 docs.kraken.com/api/docs/futures-api/trading/get-order-status（参数为 array of strings，query）。
- **[coverage-gap] Kraken POST 参数位置**
  - 现状：rest.rs:376-393, 427-433：所有请求（包括 Kraken 的 POST）都把参数放进 URL query，send_empty() 发空 body。
  - 覆盖：没有任何 Kraken 签名 POST 到达过 loopback。
  - 缺口：官方文档自相矛盾：各端点规格（send-order、edit-order、orders/status）写的是 query 参数；futures-rest 指南写的是状态变更调用把参数“submitted in the request body”。实网接受哪一种没有核实；Authent 必须与实际被解析的那一份数据一致。
  - 依据：本轮 WebFetch 读取了 send-order、edit-order 页面（query parameters）和 guides/futures-rest（Calls and Returns：request body）。
- **[coverage-gap] outcome.rs 判定**
  - 现状：outcome.rs:141 classify。Kraken 依据 sendStatus / editStatus / cancelStatus，以及 orderEvents 必须只有一个对应事件；Binance 依据 code 白名单加 HTTP 4xx、-1008 加 503，成功时走 reconcile::order_status，并要求 positionSide=BOTH。
  - 覆盖：outcome.rs:347 kraken_rules（29 个用例）、:575 binance_rules（约 35 个用例），用手工构造的 Response，body 是“改写过的官方示例”；execution_outcome_tests.rs 经 AsyncDispatch::poll（注入结果）验证了状态推进。binance_private_frames.rs:89 用 fixtures/binance/newOrder.json 做输入，但测的是 reconcile::order_status，不是 classify。
  - 缺口：Kraken 的 sendorder、editorder、cancelorder 响应体没有像 Binance fixtures/README.md 那样逐字保存官方示例，都是测试里手写的 JSON，与文档原文的差异无法复核。Binance 默认 ACK 响应的实际字段集没有核实（文档没说明 ACK 返回哪些字段）。Kraken 撤单成功时，receipt 比较的是 order.total 与旧的 total（reconcile.rs:127-134），而 cancel 事件里 quantity 是原始量还是剩余量，未核实。
  - 依据：outcome.rs:327-344 的 k_order / k_status 为手写；tests/fixtures/kraken 下只有公开 WS 帧；fixtures/binance/newOrder.json 只在 binance_private_frames.rs:91 被引用。
- **[coverage-gap] 未知 → 查询 → 内核状态推进**
  - 现状：AsyncDispatch::poll 在 uncertainty 存在时发 Event::Timeout（execution.rs:740-752），命令变为 Unknown 并带上 reconciliation_required。之后 driver.rs:815 启动 Recovery，Commit 阶段（auto_recovery.rs:454-476）对每个 Attempted/Unknown 命令尝试 reconcile::receipt。Binance 另外在 Lookups 阶段（auto_recovery.rs:296-325）对窗口外的订单发 Query::Order。
  - 覆盖：bounded_recovery.rs 用合成的 Io（Venue0，tests/bounded_recovery.rs:172），只有 Binance，没有 Unknown 命令；Query::Order 返回 unreachable 或空（:173-218，没有 Order 分支）。lookup_candidates、merge_active、attribute_known_trades 只有单元测试。session.rs:800 confirm_order 只能从 control 由人工注入 raw（control.rs:163）。
  - 缺口：“下单超时或响应未知 → 恢复读开放订单、历史、单查 → receipt 把 Unknown 变成 Confirmed 或终态 → 解除闸门”这一整条从来没有在任何测试里串起来，Kraken 和 Binance 都没有，更不用说经过真实的 AsyncReads 线程和 HTTP。Kraken 的 history_facts::orders 是否能把 Kraken 订单历史还原成可用于 receipt 的 Order，在 Unknown 场景下也没被验证过。
  - 依据：auto_recovery.rs:467-476；tests/bounded_recovery.rs:302-410 的测试名只涉及请求数、分片、去重、watermark、retention。
- **[minor] Binance 时间戳与 recvWindow**
  - 现状：driver.rs:602 用本地 SystemTime 作为 timestamp_ms，签名请求一律带 recvWindow=5000（rest.rs:65,378）；启动时和周期性的 check_binance_clock（rest.rs:88）保证偏移不超过 server_uncertainty_ms，且留在 recvWindow 内。
  - 覆盖：rest.rs:817 documented_server_time_bounds_the_clock_offset 用的是官方 serverTime 示例。
  - 缺口：从 timestamp 生成到 worker 实际发出，最多会隔 maximum_admission_ms（execution.rs:629-633）。没有任何配置校验保证 server_uncertainty_ms + maximum_admission_ms < recvWindow（BINANCE_RECV_WINDOW_MS 只在 rest.rs 内使用）。超出时 Binance 会回 -1021，被归为 NotExecuted（outcome.rs:97），所以是安全的，但会造成持续拒单。
  - 依据：grep BINANCE_RECV_WINDOW_MS 在 rest.rs 之外无引用；driver.rs:131-141 只校验 maximum_admission_ms ≥ timeout_ms 和 lease 的关系。
- **[coverage-gap] deadman 写入（protection 路径）**
  - 现状：driver.rs:699-790 用 AsyncReads::poll 加 WriteAuthority 发 service::deadman_request，然后做 validate_deadman_response，最后写 ServiceRenewed。
  - 覆盖：binance_rules.rs:186 documented_countdown_reply_confirms_only_the_requested_countdown（官方示例）；connectors.rs:546 deadman_receipt_checks_scope_and_exact_duration（Kraken 响应为手写）；service.rs:583 pending_read_poll_is_nonblocking_and_does_not_admit_again（注入 PendingRead）。
  - 缺口：worker 线程里以 WriteAuthority 重新取 guard，加上 permit 的 compare_exchange、真实发送、ServiceResponse 和 ServiceRenewed，这条在 Driver 里的组合从未执行过。Kraken cancelallordersafter 的响应没有使用逐字保存的官方示例。
  - 依据：service.rs:521-563 的线程体没有被任何测试执行（唯一的测试直接构造 pending，从不走 else 分支）。
- **[coverage-gap] fencing 准入**
  - 现状：mm-core fencing.rs 的 Authority guard / acquire / renew；AsyncDispatch::start 中 execution.rs:604-610 先预检，再在 :636-643 由 worker 重新打开并 guard。
  - 覆盖：connectors.rs:871 watchdog_fork_preserves_source_and_old_owner_is_fenced、:940 independent_process_fencing_clock_has_shared_origin，以及 fencing.rs 自身的单元测试（具体数量未逐一核对）。
  - 缺口：fencing 与下单发送在同一线程或进程里串起来（旧 owner 在 worker 中途失去租约时，请求必须不出站）没有测试走到，因为 start 从未被调用。
  - 依据：execution.rs:636-643 只能经 AsyncDispatch::start 进入。

未核实：
- Kraken 的 POST 参数实网接受 query 还是 body：官方端点规格与 futures-rest 指南说法矛盾，没有实网证据。
- Kraken orders/status 的数组参数实际编码（重复键或其他形式）：文档没有说明。
- Kraken Authent 用编码后的 postData 加空 nonce，是否与官方或第三方 SDK 的向量一致：文档没有给出带结果值的示例。
- Binance newOrderRespType=ACK 默认响应包含哪些字段（例如是否一定有 positionSide、executedQty、price），会影响 classify 能否判定为 Accepted：文档没有说明。
- Kraken cancelorder 成功事件里 order.quantity 是原始量还是剩余量，影响 reconcile::receipt 中 total 的比较。
- mm-core 中 fencing.rs 和 request_budget.rs 单元测试的具体数量和名称没有逐一核对。
- Kraken history_facts::orders 对 /api/history/v3/orders 响应的解析是否对照过官方示例，这次没有展开读 history_facts.rs。
- demo-futures.kraken.com 曾返回 301（EXCHANGE_CONNECTIONS.md:99），原因未核实。demo-fapi.binance.com 已由官方 general-info 确认是测试网 REST 主机。

### 审计员摘要

审计对象：45c2ef4 检出 wt-accept，只读，没有运行 cargo。

结论：保护路径的内核状态机测得比较密，包括 safety.rs、engine.rs 的 next_work/exit_plan/Trip/ClearTrip/ClockDiscontinuity，以及 fencing.rs 和 fork_recovery。生产编排层几乎没有被任何测试执行过。

1）所有测试都没有构造过 crate::driver::Driver。全仓只有 daemon.rs:1197 一处调用 Driver::with_claim，而它依赖 Credentials::from_env；Binance 还要在启动时联网测时钟（driver.rs:153）。因此下面这些都从未在测试里执行过：Driver::tick_with_ingress 里的 deadman 异步续期（driver.rs:699-791）、safe_exit 和 AsyncDispatch::start 的真实发送（driver.rs:503-557、execution.rs:540）、begin_shutdown，以及带 execution 的 stop 到 Stopped{clean} 的全过程。

2）致命过载停机前的紧急撤单，4 个测试全部用 ScriptedExit 替身（daemon.rs:4286-4328），真实的 `impl StopExit for Driver`（daemon.rs:883）没有被执行过。

3）watchdog::run（watchdog.rs:21）只被 main.rs:316 调用。唯一的 CLI 测试 egress_cli.rs:126 只验证合规停机文件会拒绝启动。没有任何测试让 primary 和 watchdog 两个真实进程一起跑。两者之间的协调只有一样东西：共享的 authority 租约文件（fencing.rs，flock try_lock 加 CLOCK_MONOTONIC 加 term）。核心 WAL 的读取不加锁（journal.rs:1662）；emergency WAL 是另一个文件，primary 再启动时不会去读它。

4）静态推导出一个可能阻断首次实盘的问题（未运行验证）：execution 要求 recovery.health_ttl_ms ≤ 5000（daemon.rs:469-483），健康截止时间等于当时加上这个 ttl（auto_recovery.rs:533-567）。Driver 要求 maximum_admission_ms ≥ timeout_ms（driver.rs:133），而示例的 timeout_ms 是 10000。续期 deadman 时又要求当时加上 maximum_admission 早于所有健康截止时间，否则直接返回 Err（driver.rs:716-732）。tick 一返回 Err，就锁存 driver_failure 并停服，而且这条路径不走紧急撤单（daemon.rs:1997-2016）。另外，确认续期时要求从请求到确认不超过 delivery_budget_ms（示例为 100ms，safety.rs:170），从发出到确认的时间要包含一次跨洲 HTTPS 往返，超了同样会让服务致命停机。

5）stop 文件流程和 clean 判定只在纯公开的无 execution 配置下测过（例如 daemon.rs:3224），而且测试只用 duration 触发停机，没有一个测试真正创建 stop 文件。代码里没有 SIGTERM/SIGINT 处理，与 OPERATIONS 要求的“受控信号进入同一停机状态”不符。

6）合规停机：daemon 循环里的 Trip("compliance_halt") 分支（daemon.rs:1401-1417）没有测试；egress 层测得充分。

在没有账户的前提下，最有效的深化办法（只读得出的建议）：
- 给 REST 加一个和 stream 同类的 loopback host 接缝。现在 rest.rs:388 直接拼 https://{rest_host}，host 写死在 lib.rs:46-51；仓库里已有 localhost 的 TLS 证书和 public_stream_loopback 的模式可以照搬。再把 Binance 启动时的时钟检查改为可注入。这样就能用合成凭据、在本地 mock 交易所上驱动真实的 Driver，把 deadman 续期、撤单/减仓、stop_exit、shutdown clean 端到端跑一遍。mock 的回执直接取官方文档示例。
- 做一个两进程演练：用 CARGO_BIN_EXE 起 serve（指向 loopback），kill -STOP 让 primary 挂起，再起 watchdog。验证三件事：新 term 能拿到并 fence 掉旧 owner，primary 恢复后被拒绝发送，emergency WAL 是独立的。
- 增加一个配置一致性测试：取一份能通过全部校验的 execution 配置，证明 deadman 续期窗口和 delivery_budget 是可以满足的。

- **[coverage-gap] deadman 续期：生产路径（Driver 的 protection 异步写）**
  - 现状：driver.rs:699-791 在 next_work==RenewDeadman 时用 AsyncReads::poll(write=Some(WriteAuthority)) 发请求（service.rs:372-576）；worker 线程持有 authority guard 跨越 HTTP；回来后由 validate_deadman_response 校验（service.rs:58-86），再提交 ServiceRenewed 到 DeadmanConfirmed，最后是 Safety::confirm_renewal（safety.rs:165-178）
  - 覆盖：只有部件级测试：请求和回执的形状对照官方示例（binance_rules.rs:183-209、connectors.rs:546-563）；AsyncReads 只测了 write=None、pending 由测试注入的情况（service.rs:583-695）；内核续期事件直接 apply（safe_exit.rs:192、model_reactor.rs:112）
  - 缺口：没有任何测试构造 Driver（全仓唯一的构造点是 daemon.rs:1197，Credentials::from_env 在 driver.rs:142）。Deadman 写的 worker 线程、guard 跨 HTTP 持有、写到一半时跳过租约续期（driver.rs:580-582）、READ_PENDING 轮询、ServiceRenewed 提交，这些都从未执行过
  - 依据：grep 'Driver::new|with_claim' 在 tests/ 和 src 的测试模块中都没有命中；AsyncReads::poll 的 write 参数只在 driver.rs:763 传 Some(proof)
- **[blocks-first-live] deadman 续期：健康窗口与 admission 上限互相冲突，导致致命停机**
  - 现状：driver.rs:716-732：未在写时，只要当时加 maximum_admission_ms 不早于任一健康截止时间，就 return Err。daemon.rs:1997-2016 把 tick 的 Err 一律当作 driver_failure，Trip 后返回 Err 停服，不调用 stop_exit
  - 覆盖：无
  - 缺口：execution 下 recovery.health_ttl_ms 不能超过 5000（daemon.rs:469-483）。健康截止时间是 recovery 当时加 health_ttl（auto_recovery.rs:533-567），私有传输截止时间是最后一个私有 pong 加 ttl（session.rs:626-634），而 ping_interval 示例是 15000。Driver 要求 maximum_admission_ms ≥ timeout_ms（driver.rs:133），示例 timeout_ms=10000。在这组示例参数下，续期条件永远不成立，第一次续期就会致命停服。即使把 timeout 调小，只要健康快到期时恰好需要续期，也会停服，而且不先撤单。daemon validate 没有校验 maximum_admission、recovery.health_ttl 和 ping_interval 之间的关系。仓库里没有任何 execution 配置样例可以对照
  - 依据：driver.rs:731 `return Err("deadman health expires before bounded write".into())`；daemon.rs:469 `MAXIMUM_EXECUTION_DELIVERY_MS: u64 = 5_000`；examples/*-service.json 的 timeout_ms=10000、ping_interval_ms=15000；只有 daemon.rs:2458/2487 测试里出现过 maximum_admission_ms=10。这是静态推导，未运行
- **[likely-bug] deadman 确认窗口：delivery_budget_ms 太小**
  - 现状：Safety::confirm_renewal 要求确认时刻减请求时刻小于 delivery_budget_ms（safety.rs:170）。请求时刻在 ServiceAttempt（主线程准入时，engine.rs:1355-1366），确认时刻是下一轮循环 poll 到结果时（driver.rs:780-785）
  - 覆盖：只有内核单测，请求和确认在同一时刻（safe_exit.rs:192-197，now_ns 都是 0）
  - 缺口：示例 delivery_budget_ms=100，但要包含 HTTPS 往返、可能的新 TLS 握手、worker 调度和主循环轮询。超出后 confirm_renewal 返回 Err，engine.apply 失败，tick 返回 Err，结果仍是 driver_failure 致命停服。没有任何真实或 loopback 时延下的测试
  - 依据：examples/kraken-service.json:170、binance-service.json:198 的 "delivery_budget_ms": 100；safety.rs:170
- **[likely-bug] deadman 回执校验：Kraken 的严格相等**
  - 现状：service.rs:69-73 要求 triggerTime - currentTime 恰好等于 timeout 秒数乘 1e9 纳秒
  - 覆盖：connectors.rs:546，用的是自造的整秒回执
  - 缺口：仓库里没有 Kraken cancelallordersafter 的官方示例 fixture（tests/fixtures/kraken 下没有）。真实回执如果有毫秒级差异，每次续期都会校验失败，同样落到致命停服。我尝试打开 docs.kraken.com 的两个候选页面，都是 404，没能核对
  - 依据：tests/fixtures/kraken/ 只有公开行情的 fixture；service.rs:71-72
- **[minor] deadman 第二条路径：同步的 Session::step 和 service::renew_deadman**
  - 现状：session.rs:831-914 的 Session::step 处理 RenewDeadman 时调用 service::renew_deadman（service.rs:88-125），Submit 时调用 execution::dispatch
  - 覆盖：无，而且生产代码也没有调用方
  - 缺口：Session::step 在全仓没有任何调用者，是 pub 的死代码。它和 Driver 的续期逻辑是并行的两套，容易让人误以为续期已经被覆盖
  - 依据：grep '\.step(' 除 scan/recovery/exit 外没有命中；renew_deadman 唯一的调用点是 session.rs:881
- **[coverage-gap] 致命过载停机前的紧急撤单（stop_exit）**
  - 现状：daemon.rs:1354-1395 的 stop_exit 闭包调用 exit_before_stop（daemon.rs:920-945）；有 driver 时走 `impl StopExit for Driver`（daemon.rs:883-890），即 tick_with_ingress(false)；触发点在 daemon.rs:1581（私有过载）和 1616（重复的公开过载）
  - 覆盖：daemon.rs:4389、4406、4438、4459 这 4 个测试，全部注入 ScriptedExit 替身（daemon.rs:4286-4328），不发请求，只数步数；execution_outcome_tests.rs:1013 在真实内核状态上测了 exit_work_pending 的判定
  - 缺口：真实的 Driver 退出路径从未执行：私有连接已断开后 safe_exit 能不能发出撤单、AsyncDispatch 的 worker 能不能在 timeout_ms 内完成、settled 和 quiescent 的判定，都没测过。另外，driver_failure 停服（daemon.rs:1997）和合规停机两条路径根本不调用 stop_exit
  - 依据：daemon.rs:4283 的注释写明 'Scripted stand-in for the driver's emergency exit'；run_with_exit 的 injected_exit 只在 driver 为 None 时才会用到（daemon.rs:1358-1361）
- **[coverage-gap] SafeExit 分档与 Work::Emergency 的内核推导**
  - 现状：engine.rs:132-151 定义 ExitTier::of，只有 mark_loss_limit、risk_budget_exceeded、session_expired、watchdog_takeover 这几个原因属于 Reduce 档；exit_plan 在 engine.rs:1244-1331；exit_reduce 和 limit_exit 在 1113-1213；next_work 在 3932-4042 把 Emergency 排在最前；safety_sendable 在 1069
  - 覆盖：mm-core/tests/safe_exit.rs 共约 20 个用例，覆盖分档、先撤后减、过零、拒绝退避、仓位未确认等待等，都是真实内核状态；engine 和 handoff::dispatch 也有直接测试
  - 缺口：内核层覆盖充分。但从 SafeExit 计划到真实下单请求（execution.rs 140-260 的 reduceOnly 和 IOC 参数）再到回执，只用 execution_outcome_tests 注入的回执测过 poll，从未经过 AsyncDispatch::start 真实发送。另外 shutdown_requested 属于 CancelOnly 档，有资金且有持仓的运行只要停机，就一定是 unclean（daemon.rs:2378-2408 要求仓位为 0），文档没有点明这一点
  - 依据：execution_outcome_tests.rs:373-392 自己构造 AsyncDispatch 并注入 receiver；AsyncDispatch::start 只在 driver.rs:531 和 946 被调用
- **[minor] Trip/halt 的锁存与清除**
  - 现状：Trip 和 TripReduce 在 engine.rs:2641-2655，会清掉健康、设置 emergency_reason、把仓位置为未确认；ClearTrip 在 engine.rs:1547-1574，要求当前完整的对账结果；对账后会自动清除一组原因（session.rs:760-797，包括 private_*、account_refresh_required，以及按条件加入的 shutdown 和 clock）；ClearCleanShutdown 在 engine.rs:2669-2691
  - 覆盖：safe_exit.rs:1996、628、718，daemon.rs:3224（干净停机重启，纯公开配置），以及 runlog 的原因映射测试
  - 缺口：control socket 允许注入 Trip、ClearTrip、Reconciliation、Health、Prepare（control.rs:140-155）。设计 15.7 要求生产环境不得把这当后门，现在没有生产与开发的区分开关。另外，带 private 时 shutdown_requested 依赖“首次完整对账自动清除”，这条从未在带 private 的情况下测过
  - 依据：control.rs:151 `| Event::ClearTrip { .. }`；session.rs:767-769
- **[likely-bug] 停机流程：从 stop 文件到 Stopped{clean}**
  - 现状：daemon.rs:1419-1459：stop 文件出现或到达 duration 时，Trip SHUTDOWN_HALT，driver.begin_shutdown（driver.rs:451，置 emergency_only），然后循环到 shutdown_is_clean 为真或到达 maximum_cycle_ms；收尾在 daemon.rs:2033-2065，依次 BookInvalid、Trip private_connection_lost、写 Stopped{clean}
  - 覆盖：daemon.rs:3224 等测试，全部是纯公开配置、无 execution，用 duration 而不是 stop 文件触发；shutdown_is_clean 的判定函数有单测（daemon.rs:2413）
  - 缺口：没有任何测试创建 stop 文件。带 execution 时撤单、对账后得到 clean=true 的端到端过程从未执行。代码里没有 SIGTERM/SIGINT 处理（grep 不到 signal），systemd stop 或 kill 会直接结束进程，不撤单、不写 Stopped，与 OPERATIONS 和设计 15.7 要求的“受控信号进入同一停机状态”不符
  - 依据：grep 'sigterm|signal_hook|ctrlc|libc::signal' 无结果；grep 'fs::write(.*stop' 无结果
- **[coverage-gap] watchdog 的独立接管与 fencing**
  - 现状：watchdog.rs:21-121：轮询 authority.inspect，租约过期后 acquire 新 term；fork_recovery_with_policy（engine.rs:4108-4192）把核心 WAL 复制到 emergency WAL，复制过程中续租，再 Restart 并 Trip watchdog_takeover（属于 Reduce 档）；然后用 run_claimed(claimed=term) 以 emergency_only 运行；stop 文件改为 emergency_wal 换成 .stop 扩展名
  - 覆盖：fencing 的同进程单测（connectors.rs:871-918，旧 term 被拒）；fork 的内容和撕裂尾测试（connectors.rs:919-936、engine_tail.rs:81-97、safe_exit.rs:1476-1530）；CLOCK_MONOTONIC 的共享原点只在同一进程内比较过两个 Clock（connectors.rs:937-955）；watchdog CLI 只测了合规停机文件会拒绝启动（egress_cli.rs:126-141）
  - 缺口：watchdog::run 从未被测试调用，也没有两个真实进程并行的测试：primary 挂起再复活、guard 跨 HTTP 持锁期间 watchdog 的 inspect 和 acquire 会怎样、复制期间租约变化、emergency 存储故障，都没测。fencing 只没有 release 操作，primary 正常停机后租约自然过期，常驻的 watchdog 会立即接管并进入 Reduce 档，文档没有说明这一点。primary 在接管之后再启动时，只读自己的核心 WAL，看不到 emergency WAL。两者用同一个 binding，client_id 只由 namespace 和 order_id 决定（execution.rs:53-66），primary 可能复用 watchdog 用过的命令号，造成 cliOrdId 冲突或对账误归属（未核实有没有其他机制挡住）
  - 依据：grep 'watchdog::run' 只命中 main.rs:316；fencing.rs 只有 create、open、inspect、acquire、renew、guard，没有 release；Journal 读取不加锁（journal.rs:1662-1674）
- **[minor] compliance halt**
  - 现状：network.rs:379-600：收到 451 或 403 时持久化 compliance_halt.json，进程内用 OnceLock 置位，此后 check() 拒绝一切请求，包括撤单；daemon 循环在 daemon.rs:1401-1417 Trip compliance_halt 后直接 Err 停服，不做 stop_exit，由 deadman 兜底；watchdog 和 serve 启动时 arm 会拒绝（main.rs:313）
  - 覆盖：egress_halt.rs（持久化、粘滞、按 hash 清除、跨进程）、network.rs:670（WS 握手遇到 451/403）、rest.rs:627-693、egress_cli.rs（CLI 拒绝）
  - 缺口：daemon 主循环里的 compliance Trip 分支没有测试。执行中途触发停机后，挂单只能等 deadman 到期，而 deadman 无法再续，这是有意的设计；但等待时长取决于 countdown_ms（示例 10s），没有端到端验证
  - 依据：grep '"compliance_halt"' 只命中 daemon.rs:1403 和 runlog 的映射
- **[coverage-gap] deadman 与 Trip、时钟跳变的交互（内核）**
  - 现状：halt 期间 next_work 不再返回 RenewDeadman（engine.rs:3979-3981），deadman 自然到期；ClockDiscontinuity 丢弃已确认的续期（engine.rs:2656-2667）；Restart 把续期清空（safety.rs:117-122）；request_renewal 在整段 horizon 过期后才允许开新一代（safety.rs:134-146）
  - 覆盖：safe_exit.rs:2047；daemon.rs:3494（时钟跳变，纯公开配置）
  - 缺口：safety.rs 的续期状态机没有专门的单测覆盖：UNKNOWN 续期、旧代际 ACK、超时后开新一代、armed 边界。这些在 EXECUTION_SAFETY_ACCEPTANCE 的 deadman 一行里都有要求；docs/LEGACY_REVIEW_MAPPING_20261110.md:223 也记录过这个缺口
  - 依据：grep 'request_renewal|confirm_renewal' 在 tests/ 中只能通过 Event::DeadmanRequested 和 DeadmanConfirmed 的正常路径间接命中

未核实：
- Kraken cancelallordersafter 的真实回执里，triggerTime 减 currentTime 是否恰好等于 timeout：docs.kraken.com 的两个候选 URL 都返回 404，没能核对
- Binance 和 Kraken 的 WS 服务端会不会回应客户端主动发的 ping（会不会回 pong）。这决定在私有流安静时，私有传输健康能否维持
- macOS 上 CLOCK_MONOTONIC 在休眠期间是否继续计时，以及重启后 clock_epoch 不变会不会让 fencing 永久报“epoch changed or regressed”
- primary 在 watchdog 接管之后重新启动，是否有其他机制阻止 client_id/命令号与 watchdog 冲突
- 真实部署用的 execution 配置值（timeout_ms、maximum_admission_ms、recovery.health_ttl_ms）：仓库里没有样例，blocks-first-live 那条结论是按示例的 timeout_ms 和校验上限静态推导出来的
- 所有结论都来自读代码和 grep，没有运行任何构建或测试

### 审计员摘要

我审计了提交 45c2ef4 上私有流、对账和恢复的完整链路，只读代码和官方文档，没有构建、没有跑测试。

**按段的结论**
- **认证与订阅**
  - Kraken：签名算法在 auth.rs:61-85，帧收发在 stream.rs:417-424、562-615，字段名与 docs.kraken.com 的 fills 页示例一致。签名只有 connectors.rs:494-501 一个离线测试，只断言了长度，没有对照官方算例。
  - Binance：listenKey 在 rest.rs:176-224，创建在 stream.rs:345-372，30 分钟续期在 stream.rs:517-538，过期判断在 stream.rs:154-158。路由 `/private/ws/<listenKey>` 与新版 user-data-streams 页一致，但创建和续期的实际请求从没被测试驱动过。
- **私有帧解码**：在 private.rs:55-216。
  - Binance 的测试 binance_private_frames.rs 用了官方示例，但 TRADE 那一帧的值是测试自己填的。
  - Kraken 的私有帧没有任何官方夹具，connectors.rs:430、515 是手写帧，比如 fee_paid 写成了字符串，而官方示例是数字。
- **去重与乱序**：在 private.rs:218-278 和 session.rs:533-568，只有 schedule_recovery.rs 测过 gap 和 anchor。
- **对账与恢复各阶段**：在 auto_recovery.rs:177-578。只有 bounded_recovery.rs 驱动过，而且只有 Binance、只用合成 venue、只在空仓且无历史的情况下；Kraken 的 Recovery 一次都没有被执行过。
- **清除条件**：在 engine.rs:1508-1574 和 session.rs:759-799。

**本轮新发现、文档已核实的阻断问题（Kraken）**
- **私有健康永远是 missing**：Kraken open_positions 的订阅快照，feed 值就是 `open_positions`，不带 `_snapshot`。session.rs:529-531 只在 feed 以 `_snapshot` 结尾时记录快照，private_ready()（session.rs:133-141）因此永远返回 false。
- **恢复周期必然超时**：Commit 阶段 auto_recovery.rs:366-368 一直返回 Pending，直到 auto_recovery.rs:185-193 报“recovery cycle exceeded”，driver.rs:861 把这个错误当致命错误上抛。

**对账可能永远完不成的情形**
- **交易所自行撤单**：比如 Kraken 的 dead_man_switch、liquidation、not_enough_margin，或 Binance 倒计时撤单触发。内核没有任何事实能把订单置为终态，恢复每轮都报 order_difference。AccountChanged 之后 last_recovery_ns 被置 0，于是立刻再起一轮，形成无限循环。
- **Binance 等价现金口径**：取的是 isolatedWallet 减去持仓名义。测试替身 bounded_recovery.rs:213 把 isolatedWallet 当作整个账户现金（空仓时等于 1000 USDC），这个假设本身没有对照文档。
- **Binance 空仓无挂单**：positionRisk v3 不返回这个交易对，account.rs:157-159 直接报错。
- **Kraken 首个快照为空**：锚点从不建立；private_sequence_unanchored 不在清除表里（已有记录 g3-29）。

**对账可能错误完成或形同虚设的情形**
- **overlap 水位线自己比自己**：auto_recovery.rs:477-483 从 engine 自己的 source_sequences 取水位线，recovery.rs:66-76 再拿同一个状态去比，所以永远不会报 private_overlap。
- **完整性标志写死**：fills、cash、orders 三个完整性标志在 auto_recovery.rs:496-498 恒为 true。真正起把关作用的只有持仓和现金的逐原子比较。

**没有账户时还能把验证推深的办法**
1. 把 Kraken 私有四个 feed 的官方快照和增量示例、Binance 的 TRADE_LITE / ACCOUNT_UPDATE / ACCOUNT_CONFIG_UPDATE 示例做成夹具，接入 session.private_at 和 private_ready 的断言。
2. 用现有的 loopback WebSocket 加 run_with_clock，搭一个私有 challenge 服务端，端到端断言 private_ready 记录和健康状态。
3. 用官方 REST 示例给 Kraken 写一个 Recovery::step 的整轮测试，覆盖 accounts、openpositions、openorders、history 的 orders / executions / account-log。
4. 把交易所侧的钱包、均价公式和内核账本写成性质测试，覆盖多笔不同价成交和逐仓保证金划转。
5. 用官方算例核对 Kraken 签名，以及 orders/status 的数组参数怎么编码。

- **[blocks-first-live] Kraken 私有就绪判定 / 恢复 Commit 阶段**
  - 现状：session.rs:133-141 private_ready() 要求 private_snapshots 同时含 private/fills、private/open_orders、private/open_positions、private/balances。session.rs:527-531 只在 feed 以 _snapshot 结尾时插入快照记录。auto_recovery.rs:366-368 在 Commit 阶段遇到 !private_ready() 就返回 Pending。session.rs:164-170 的私有 FeedHealth 也依赖它。
  - 覆盖：无。tests 目录里没有 open_positions、balances_snapshot 的帧，也没有任何对 private_ready() 的断言；Kraken 的 Recovery::step 从未被任何测试驱动过（Recovery::new 只出现在 bounded_recovery.rs:278，且是 Binance）。
  - 缺口：官方文档 docs.kraken.com/api/docs/futures-api/websocket/open_position 的订阅快照 feed 值是 "open_positions"，不带 _snapshot 后缀；balances 和 open_orders 的快照则分别是 balances_snapshot 和 open_orders_snapshot。所以 private/open_positions 永远不会进入 private_snapshots，private_ready() 恒为 false。后果有两个：Kraken 私有健康永远是 missing，不能报价；每个恢复周期都卡在 Commit 返回 Pending，直到 auto_recovery.rs:185-193 报 "recovery cycle exceeded declared time bound"，driver.rs:861 的 Err(reason) => return Err(reason) 把这个错误上抛成 driver 致命错误。reconciliation_required 永远清不掉。
  - 依据：已用 WebFetch 核对 Kraken open_position、balances、open_orders 三个页面的快照 feed 值。代码位置：session.rs:529-531、session.rs:135-137、auto_recovery.rs:366-368、driver.rs:851-862。
- **[likely-bug] 交易所侧终止的订单（非本系统命令）**
  - 现状：内核中订单只在三种情况下变为终态：orders.rs:65-69 成交量达到总量（close_if_filled）、orders.rs:99-106 下单被拒、orders.rs:128-145 回执对账（只针对 Attempted 或 Unknown 的命令，见 auto_recovery.rs:454-476）。recovery.rs:103-110 发现 terminal 不一致就报 order_difference。Kraken 的移除消息（没有 order 字段，只有 order_id、is_cancel、reason）在 private.rs:108-112 被直接跳过，而且因为 orders 为空，session.rs:591-598 也不会触发 account_refresh_required。
  - 覆盖：无测试。grep 整个仓库，order_difference 只出现在 recovery.rs。
  - 缺口：以下情况由交易所主动撤掉挂单，内核里订单仍是非终态，而 REST 历史或活动单查询显示终态或缺失：Kraken 的 dead_man_switch、liquidation、not_enough_margin、market_inactive、cancelled_by_admin（reason 取值已对照 open_orders 文档）；Binance 倒计时撤单（countdownCancelAll）触发；强平或 ADL。此时没有任何事实能把订单置为终态，每轮恢复都报 order_difference。session.recover 返回带 issue 的报告，auto_recovery.rs:505-507 走 AccountChanged，driver.rs:868-871 把 last_recovery_ns 置 0，立即开始下一轮，形成无限的 REST 恢复循环。reconciliation_required 永远保留。deadman 本身就是设计内会触发的路径。
  - 依据：engine.rs:2622-2634 的 Fill 处理、engine.rs:1508-1546 的 Reconciliation 只比较不改写；mm-core 中 grep "terminal = true" 只命中 orders.rs:67 和 orders.rs:105。
- **[likely-bug] 恢复的 private overlap 水位线**
  - 现状：auto_recovery.rs:477-486 从 engine.state().source_sequences 里取所有 private/* 源（排除 private/history）作为 private_watermarks，然后在 recovery.rs:66-76 与同一个 state 的 source_sequences 比较：seen < watermark 时报 issue。
  - 覆盖：bounded_recovery.rs 只在 round() 里手工调用 session.transport() 让 private/transport 出现（bounded_recovery.rs:275-276），不会出现 overlap issue。schedule_recovery.rs 和 history_facts.rs:349 则是手工构造 watermarks。
  - 缺口：水位线取自被检查的状态本身，所以 private_overlap 这条 issue 永远不会出现，“私有流已覆盖到 REST 快照之后”这一完整性条件实际没有被检查。这些水位线也只是内核帧计数，不是交易所的 seq 或时间。完整性标志 fills_complete、cash_complete、orders_complete 在 auto_recovery.rs:496-498 写死为 true。目前起实际把关作用的只有持仓和等价现金的逐原子比较（recovery.rs:80-85）：漏掉的成交会让比较失败，因此不至于静默放行，但会退化成反复 AccountChanged。
  - 依据：auto_recovery.rs:477-483、recovery.rs:66-79、auto_recovery.rs:492-499。
- **[blocks-first-live] Binance 等价现金口径（isolatedWallet）**
  - 现状：account.rs:166-181：wallet 取 positionRisk 行里的 isolatedWallet，equivalent_cash = isolatedWallet − entryPrice×持仓。recovery.rs:83 要求它与 ledger.cash_product_atoms 逐原子相等。account.rs:67-69 还要求能整除。
  - 覆盖：bounded_recovery.rs:207-214 的合成 venue 在空仓时返回 isolatedWallet = 1000 USDC（等于 initial_cash），也就是把逐仓钱包当成整个账户现金。binance_private_frames.rs:107-118 只测了解码。
  - 缺口：测试替身写死了一个未对照文档的口径。按逐仓语义，空仓时 isolatedWallet 应为 0，持仓时约等于划入的保证金（这一点未核实，文档 schema 是动态加载的，WebFetch 没抓到）。如果真实语义如此，那么首次恢复（initial_cash ≠ 0）、任何持仓期间、以及有过已实现盈亏之后，都会恒报 equivalent_cash_difference，并进入上面描述的无限恢复循环。entryPrice 是舍入值，多笔不同价成交后也难以逐原子相等。LEGACY_REVIEW_MAPPING g2-07 和 g3-20 已经以“推理，需实测”记录过这一风险；本轮补充的是：唯一驱动 Binance 恢复的测试恰好把这个假设写进了替身。
  - 依据：account.rs:167-181、bounded_recovery.rs:98（initial_cash: 10000000）与 :213、recovery.rs:83。
- **[blocks-first-live] Binance 空仓且无挂单时的 positionRisk v3**
  - 现状：account.rs:153-159 要求 positionRisk 返回数组中必须有绑定交易对的一行，否则报 "missing Binance position including flat state"。
  - 覆盖：只有 binance_private_frames.rs:122 一个有持仓的手写行，以及 bounded_recovery.rs 的合成行，都总是返回这一行。
  - 缺口：LEGACY_REVIEW_MAPPING g2-33 已经记录：v3 只返回有持仓或挂单的交易对。按此，系统冷启动时空仓且无挂单，首轮恢复就在 account::decode 处报错，driver.rs:861 上抛成致命错误。代码在本提交里仍未修改。
  - 依据：account.rs:157-159、auto_recovery.rs:381-393；文档口径引自 docs/LEGACY_REVIEW_MAPPING_20261110.md:173，本轮未重新抓取。
- **[blocks-first-live] Kraken 私有 fills 解码与序列锚点**
  - 现状：private.rs:63-96 解析 fills 和 fills_snapshot，fee 走 wide_atoms(money_decimals)。session.rs:533-568：锚点只取 fills_snapshot 中 seq 的最大值；增量要求 seq 恰好等于 old+1，否则 Trip private_stream_gap；没有锚点则 Trip private_sequence_unanchored。
  - 覆盖：connectors.rs:430、515 和 schedule_recovery.rs:134-160 都是手写帧，fee_paid 用的是字符串，而官方示例是数字 -0.00009142857；没有用官方示例做的夹具。
  - 缺口：1）快照为空（新账户）时不建立锚点，第一笔成交就锁存；private_sequence_unanchored 不在 session.rs:759-766 的清除表里，只能人工清除。2）官方快照示例里相邻两笔 seq 是 36 和 39，字段说明是“subscription message sequence number”，并不保证逐笔连续。3）当 money_decimals 小于费用的小数位时，每笔成交都会解码失败。以上三点已在 g3-29 记录，本提交未修改。数字与指数格式不是问题：exchange-connectors 启用了 serde_json 的 arbitrary_precision，decimal.rs 支持指数。
  - 依据：session.rs:533-568、session.rs:759-766、private.rs:84-90；Kraken fills 页面已用 WebFetch 核对（seq 36/39，fee_paid 为数字）。
- **[likely-bug] Binance 非订单类私有事件（TRADE_LITE、ACCOUNT_CONFIG_UPDATE 等）**
  - 现状：private.rs:143-199 只接受 ORDER_TRADE_UPDATE、ACCOUNT_UPDATE、MARGIN_CALL，其余事件报错。session.rs:504-510 转成 Trip private_evidence_invalid。daemon.rs:1843-1853 随即重建私有连接；重建会产生 private_disconnect，进而触发整轮恢复。binance-protocol/src/private.rs:33-160 的 execution() 支持 TRADE_LITE，但全仓库没有任何调用方，是死代码。
  - 覆盖：binance_private_frames.rs 只测了 ORDER_TRADE_UPDATE 和 listenKeyExpired。
  - 缺口：官方 user-data-streams 页列出的事件包括 MARGIN_CALL、ACCOUNT_UPDATE、ORDER_TRADE_UPDATE、ACCOUNT_CONFIG_UPDATE、TRADE_LITE、CONDITIONAL_ORDER_TRIGGER_REJECT、STRATEGY_UPDATE、GRID_UPDATE、ALGO_UPDATE、listenKeyExpired。TRADE_LITE 是否默认推送，文档页没有说明（schema 加载失败，未核实）。如果默认推送，每笔成交都会引发一次断流加整轮恢复。已在 g3-05 和 g2-26 记录。
  - 依据：private.rs:197-199、session.rs:504-510、daemon.rs:1843-1853；事件列表已用 WebFetch 核对。
- **[likely-bug] Kraken 订单状态查询 orders/status**
  - 现状：rest.rs:305-311 把 cliOrdIds 编码成 JSON 字符串 ["id"]，作为单个 query 参数随 POST 发送（send_empty）。reconcile.rs:27-31 的状态映射：ENTERED_BOOK、PARTIALLY_FILLED 为非终态，FULLY_EXECUTED、CANCELLED 为终态，其余（包括 REJECTED）直接 continue 跳过。
  - 覆盖：只有 execution_outcome_tests 里的替身响应；没有对照官方示例的夹具。
  - 缺口：官方文档：cliOrdIds 是 query 数组参数，OpenAPI 默认风格是重复键，文档没有明确写编码方式；JSON 字符串形式很可能不被接受（未核实）。状态枚举是 ENTERED_BOOK、FULLY_EXECUTED、REJECTED、CANCELLED、TRIGGER_PLACED、TRIGGER_ACTIVATION_FAILURE，文档里没有 PARTIALLY_FILLED。REJECTED 被跳过后，回执只能等恢复里的 OrderRejected 历史事件。如果编码确实不被接受，driver 的 UNKNOWN 命令就无法通过单单查询来确认。
  - 依据：rest.rs:305-311、reconcile.rs:22-31；已用 WebFetch 核对 get-order-status 页面。
- **[coverage-gap] Kraken 流成交与历史成交的身份去重**
  - 现状：流成交的 external_id 取 fill_id（private.rs:73）；历史成交的 external_id 取 event.execution.execution.uid（history_facts.rs:59-67）。两者都经 trade_identity（private.rs:218-230）哈希成内核 trade id，内核的 Order::fill（orders.rs:42-60）靠这个 id 实现幂等。
  - 覆盖：Kraken 的 history_facts::fills、cash、enrich_fees 和 Kraken Pager 没有任何测试；tests 目录下没有 executions 或 account-log 的夹具。
  - 缺口：WebSocket 的 fill_id 与历史 executions 的 execution uid 是否是同一个值，未核实。如果不同，同一笔成交会被记两次，触发 fill exceeds reachable quantity，或者让持仓翻倍，使恢复报错或报差异。account-log 的字段（asset 的大小写、info 的取值、execution、fee、realized_funding、old_balance、new_balance）也未核实：docs.kraken.com 的 account-log 页面三次尝试都是 404。
  - 依据：private.rs:73、history_facts.rs:59-82、history_facts.rs:212-283；account-log 文档未取得。
- **[coverage-gap] Kraken challenge 签名与 Binance listenKey 生命周期**
  - 现状：auth.rs:61-85：kraken_challenge 对 challenge 做 SHA256，再用 base64 解码后的 secret 做 HMAC-SHA512，最后 base64 编码；订阅请求的字段名与官方示例一致（event、feed、api_key、original_challenge、signed_challenge）。stream.rs:563-614 读取 v["message"] 作为 challenge，四个 feed 都确认订阅后发出 private_ready。Binance：stream.rs:345-372 先 POST 创建 listenKey，再连接 /private/ws/<key>；stream.rs:466-475 连接一建立就发 private_ready（不等任何帧）；stream.rs:517-538 每 30 分钟 PUT 续期，失败即断线；listenKeyExpired 由 stream.rs:154-158 识别后结束连接。
  - 覆盖：connectors.rs:494-501 只断言签名长度大于 64，没有对照官方算例；rest.rs:686-701 只测了 listenKey 遇到 403 时的合规停机；binance_private_frames.rs:28-39 测了 listenKeyExpired 的识别。私有 challenge 握手、续期、24 小时轮换都没有被 loopback 测试驱动过。
  - 缺口：路由与 Binance 文档一致（wss://fstream.binance.com/private/ws/<listenKey>，已用 WebFetch 核对）；listenKey 60 分钟有效、PUT 续期、遇到 -1125 需重新创建，与代码注释一致。主要缺口有三个：签名没有已知答案的测试向量；Binance 的 private_ready 只能证明 TCP/WS 已连上，不能证明 listenKey 有效；Kraken 私有连接是否必须在 60 秒内发一次 ping 才能保活、WS 协议层的 Ping 帧是否算数，未核实（代码每 15 秒发一次 Ping 帧）。
  - 依据：auth.rs:26-41、auth.rs:83-85、stream.rs:417-424、stream.rs:466-475、stream.rs:517-538、lib.rs:84-101。
- **[likely-bug] 恢复失败的处置与循环**
  - 现状：driver.rs:842-862：除少数限流类错误外，恢复中的任何错误都 return Err，成为 driver 致命错误。driver.rs:868-871：AccountChanged 时把 last_recovery_ns 置 0，下一个 tick 立即开始新一轮。
  - 覆盖：bounded_recovery.rs 只覆盖 Recovered 路径；AccountChanged 和错误路径没有测试。
  - 缺口：恢复期间只要出现一种不认识的 incomeType 或 account-log 类型（history_facts.rs:206、233）、不认识的历史订单事件（history_facts.rs:144）、外部成交（比如 Binance 的 autoclose- 强平成交，在 private.rs:248-252 因没有托管的 client id 而失败），服务就停机。持久存在的 issue 则表现为每个 tick 都开新一轮恢复的忙循环，且没有退避。
  - 依据：driver.rs:842-871、auto_recovery.rs:505-507、history_facts.rs:203-206。

未核实：
- Binance 的 TRADE_LITE 是否默认推送到 user data stream：文档页的 schema 是动态加载的，WebFetch 只拿到文字说明。
- Binance positionRisk v3 中 isolatedWallet 的确切语义（空仓时是否为 0、是否等于划入的保证金），以及 v3 是否省略空仓交易对：本轮没抓到页面。
- Kraken fills 的 seq 是逐条消息还是逐笔成交、是否连续：文档只写 "subscription message sequence number"，示例是 36 和 39。
- Kraken WebSocket 的 fill_id 与历史 executions 的 execution uid 是否同值。
- Kraken account-log 的响应字段与 asset 大小写：docs.kraken.com 的 account-log 页面三次都是 404。
- Kraken orders/status 的 cliOrdIds 数组编码方式（重复键还是 JSON 字符串）。
- Kraken 私有 WebSocket 是否把协议层 Ping 帧算作保活。
- Kraken history executions、orders 分页用的 next-continuation-token 头与 tradeable 参数名，以及 Kraken flex 账户的 balanceValue 减去 position price×size 能否与内核账本逐原子相等。
- 本轮没有运行任何测试或 cargo，以上测试覆盖情况都是按 grep 和阅读推断的。

### 审计员摘要

对照 docs.kraken.com 审计了检出 45c2ef4 上 Kraken 需要账户的路径，只读，没跑 cargo，没访问任何交易 API 主机。

认证、下单、撤单与 deadman 参数基本与文档一致：
- REST 签名的拼接顺序、哈希和 base64 正确：hash 的输入是 postData + nonce + endpointPath，路径去掉 /derivatives，不带 nonce（auth.rs:74-82，rest.rs:395-408）。
- 签名用的就是实际发出的 URL 编码串，符合 2024-02 以后的新签名方法。
- 私有 WS 的 challenge 流程与文档一致（stream.rs:417-424、563-581）。
- sendorder、editorder、cancelorder 的参数名与取值和文档一致：post/ioc/mkt、reduceOnly、cliOrdId、qtyMode=ABSOLUTE。cliOrdId 共 34 字符，在 100 字符上限内。
- cancelallordersafter 用整秒 timeout，参数正确。
- sendStatus/editStatus 的“明确拒绝”名单都取自文档写明“未下单/未改单”的项，其余一律判未知，方向保守。

问题集中在私有流和对账这两条从没连过账户的路径。按文档推演，第一次实连会被以下问题卡住：

1. open_positions feed 没有 `_snapshot` 后缀，但 `private_ready` 要求看到它的快照。按文档，Kraken 私有流永远不会就绪，自动恢复会卡在 Commit。这是新发现。
2. fills_snapshot 为空时不建立序号锚点；第一笔成交进入 private_sequence_unanchored，而这个状态不在恢复清除表里。已知问题 g3-29，在此提交上仍然存在。
3. fills_snapshot 会带回历史成交。其中只要有非本部署的成交（手工单、旧 deployment），每次连上私有流都会触发 private_evidence_invalid。
4. 按 examples 的 money_decimals=4，文档样例里的费用和持仓均价（9392.749993345933）都会让解码或对账报精度错误，有持仓时对账一定失败。
5. orders/status 只覆盖仍挂着的单，以及最近 5 秒内成交或撤销的单；代码使用的状态枚举与文档不一致；cliOrdIds 数组怎么序列化，文档没写。
6. 文档给的每端点 cost（manifest 里已经写对）没有接入实际预算；History 单独的 token 池也没有建模。
7. 按 examples 配置，deadman 回执必须在 100ms 内收到，倒计时 10 秒。官方建议是超时 60 秒、每 15–20 秒续一次。
8. 文档写明 sendorder 返回 403（code 95）表示账户没有该交易权限，代码却把它当成粘性合规停机，之后连撤单都发不出去。

没有账户时还能把验证做深的办法：
- 把官方 OpenAPI（docs.kraken.com/openapi/futures-rest.yaml）和各页面的官方示例原样做成 fixture，跑完整的 session/auto_recovery 链路。现有 Kraken 私有 fixture 全是自编的整数值，掩盖了上面第 1–4 条。
- 用官方 sample implementations 生成 Authent 和 challenge 的签名向量，交叉校验签名。
- 在本地 loopback 边缘回放这些文档帧，测 readiness、锚点和清除路径。
- 真实账户才能确认的项（数组序列化、qty 语义、seq 是否连续、403 场景）留到 demo-futures 账户验证。demo 账户需要你本人注册，我不能代办。

- **[blocks-first-live] 私有WS readiness：open_positions 快照命名**
  - 现状：session.rs:529-531 只把以 _snapshot 结尾的 feed 记入 private_snapshots；session.rs:133-137 的 private_ready() 要求 private/fills、open_orders、open_positions、balances 四个快照都到齐；private.rs:138-140 接受虚构的 open_positions_snapshot
  - 覆盖：无测试让 Kraken private_ready() 变为 true；tests 中没有 open_positions 帧
  - 缺口：文档里 open_positions 的快照和更新都用 feed=open_positions，没有 _snapshot 变体，所以 private/open_positions 永远进不了集合。结果是 private_ready 恒为 false，refresh_health 中 private 一直是 missing（session.rs:166-170），auto_recovery.rs:365-367 的 Commit 阶段永远 Pending，不会进入可报价状态
  - 依据：https://docs.kraken.com/api/docs/futures-api/websocket/open_position：请求写“Value: open_positions”，快照示例为 "feed": "open_positions"，没有 open_positions_snapshot。对照 balances 页：快照用 balances_snapshot，增量用 balances
- **[blocks-first-live] 私有fills：空快照锚点与清除**
  - 现状：session.rs:533-542：快照为空时 max=None，不写锚点；session.rs:555-559：第一笔 fills 增量触发 Trip private_sequence_unanchored；session.rs:759-766 的 reconcile_clears 不含该原因
  - 覆盖：tests/schedule_recovery.rs private_fills_unanchored_trips_engine 只断言会进入锁存，不测解除
  - 缺口：新账户或快照为空时，第一笔成交就进入只能人工清除的锁存，private health 永久 invalid（session.rs:155-165）。另外 session.rs:549 要求 seq 恰好加 1，但文档只说 seq 是订阅消息序号，没有承诺连续。LEGACY_REVIEW_MAPPING g3-29 记录官方样例中相邻 seq 为 36、39，此提交上问题仍在
  - 依据：https://docs.kraken.com/api/docs/futures-api/websocket/fills：seq 的说明是“The subscription message sequence number.”，没有连续性保证；已知条目 docs/LEGACY_REVIEW_MAPPING_20261110.md:174（g3-29，open）
- **[likely-bug] 私有fills：快照中的历史/外部成交**
  - 现状：session.rs:569 对 fills_snapshot 也调用 FillRegistry::facts；private.rs:247-255 要求每笔成交都有本命名空间的 cli_ord_id，且订单在 state.orders 中，否则报错；session.rs:504-509 报错即 Trip private_evidence_invalid
  - 覆盖：schedule_recovery.rs 只用其他合约的快照（fills_snapshot_other），走 symbol 过滤跳过
  - 缺口：文档说明快照是该账户的成交列表，没有 cli_ord_id 的成交（手工单）或其他 deployment 的成交都会出现在里面。同合约只要有一笔，每次私有连接（包括按连接寿命主动轮换）都会锁存，恢复清除后下一次连接又触发
  - 依据：fills 页：fills 是“A list containing fill elements of the user account.”，cli_ord_id 的说明是“returned only if the order has a client order id”
- **[blocks-first-live] 私有fills：费用精度**
  - 现状：private.rs:84-90 用 wide_atoms(fee_paid, money_decimals) 精确解析，多出的小数位报 precision loss；examples/kraken-service.json:34 中 money_decimals=4
  - 覆盖：connectors.rs:432 用自编的 fee_paid "0.01"
  - 缺口：文档样例 fee_paid 为 -0.00009142857。按名义值乘费率算出的费用不取整，用 4 位小数解码必然失败，于是每笔成交都触发 private_evidence_invalid。另外文档把 fee_paid 标为 positive float，样例却是负值，符号语义没有依据（ledger.rs:111 是 cash -= fee）
  - 依据：fills 页：fee_paid 标注为“positive float”，“Fee paid on fill.”，样例 "fee_paid": -0.00009142857；已知 g3-29
- **[likely-bug] 账户对账：持仓均价整除**
  - 现状：account.rs:24-71 的 entry_notional 要求 price×size×multiplier 能被 money_decimals 整除，否则报 'account entry notional needs finer money units'；account.rs:126 取 openpositions 的 price
  - 覆盖：connectors.rs:965 用自编的 price=100000、size=1
  - 缺口：文档中 price 是 double，样例为 9392.749993345933、9399.749966754434，是多笔成交的平均价。只要持有非零仓位，account::decode 基本都会失败，auto_recovery 拿不到 before/after 观测，有仓位后就无法恢复和对账
  - 依据：https://docs.kraken.com/api-reference/account-information/get-open-positions.md：price 是“The average price at which the position was entered into.”，样例 9392.749993345933；已知 g2-07 写的是“需实测”，文档样例已能确认会出问题
- **[coverage-gap] 账户对账：flex 金额精度**
  - 现状：account.rs:131-133 按 money_decimals(4) 精确解析 balanceValue、marginEquity、availableMargin
  - 覆盖：connectors.rs:637、964 用整数值
  - 缺口：文档只把这些字段定为 number，没有精度承诺。样例总额是 2 位小数，币种 value/collateral 有 11-12 位。一旦总额出现超过 4 位的小数，账户解码就会失败。精度无文档依据
  - 依据：https://docs.kraken.com/api-reference/account-information/get-wallets.md：FlexBalanceSummary 中 balanceValue/marginEquity/availableMargin 类型为 number；样例 XBT.value 4998.721054420551
- **[likely-bug] 订单查询 orders/status**
  - 现状：rest.rs:305-311 把 cliOrdIds 序列化成 JSON 数组串 ["mm..."]；reconcile.rs:27-31 认 ENTERED_BOOK/PARTIALLY_FILLED 为未终结，认 FULLY_EXECUTED/CANCELLED/CANCELED/FILLED 为终结，其余跳过；reconcile.rs:52-53 中 quantity/filled 为 null 时报错；auto_recovery.rs:310-323 用它核实 UNKNOWN 命令
  - 覆盖：无官方样例 fixture（capability.rs:331 为 synthetic）
  - 缺口：文档写明只返回挂单，以及最近 5 秒内成交或撤销的单，超时后再查往往已超出窗口。状态枚举实际是 ENTERED_BOOK/FULLY_EXECUTED/REJECTED/CANCELLED/TRIGGER_PLACED/TRIGGER_ACTIVATION_FAILURE，代码里的 PARTIALLY_FILLED/CANCELED/FILLED 都不存在。数组参数怎么序列化文档没写，传错可能导致查询恒为空；quantity/filled 可为 null 时整个查询失败。UNKNOWN 命令因此可能长期得不到证据
  - 依据：https://docs.kraken.com/api-reference/order-management/get-specific-orders-status.md：“Returns information on specified orders which are open or were filled/cancelled in the last 5 seconds.”；cliOrdIds 的类型为 array of string，没有 style/explode 说明
- **[likely-bug] 限速预算**
  - 现状：capability.rs:55-81 的 request_cost 写了正确的 cost（send/edit/cancel=10、cancelallordersafter=25、accounts/openorders/openpositions=2、orders/status=1），但生产代码没有调用它（只在 capability.rs 测试里用）；实际预算用 examples/kraken-service.json:122-164 的 account 100/60s，每类命令 cost=1，查询只有一个 query cost
  - 覆盖：capability.rs kraken_manifest_lookup 单测
  - 缺口：文档预算是 500 每 10 秒，按端点计费，另有 History 独立池（100 token、每 10 分钟补 100、account-log 按 count 计 1-10）。按现有配置 10 秒内可以发出 100 笔 sendorder，真实开销 1000，超过 500；History 池完全不可见。apiLimitExceeded 后进入冷却，撤单和续期都会被拖住
  - 依据：https://docs.kraken.com/api/docs/guides/futures-rate-limits：“clients can spend up to 500 every 10 seconds”；History 为“a pool of up to 100 tokens that continually replenishes at a rate of 100 every 10 minutes”；设计 FINAL_SYSTEM_DESIGN.md:1091 要求按池记账
- **[likely-bug] deadman 时序与回执**
  - 现状：service.rs:20-34 以整秒发送 timeout；service.rs:68-73 要求 triggerTime-currentTime 恰好等于 countdown；safety.rs:165-172 要求回执在 delivery_budget_ms 内到达；examples/kraken-service.json:166-171 中 countdown_ms=10000、delivery_budget_ms=100、timeout_ms=10000
  - 覆盖：connectors.rs:546 deadman_receipt_checks_scope_and_exact_duration（自编回执）
  - 缺口：官方建议超时 60 秒、每 15-20 秒续期；代码用 10 秒倒计时，每次续期 cost 25。按 examples 配置，往返时延超过 100ms 时每次续期都被判为 'stale or ambiguous deadman ACK'，永远不进入 armed，Post/Amend 被拒。HTTP 超时 10 秒也等于整个倒计时。文档没有给最大超时
  - 依据：https://docs.kraken.com/api-reference/order-management/dead-mans-switch.md：建议每 15-20 秒调用、超时 60 秒；参数 timeout 为 uint32 秒；样例 triggerTime 恰好比 currentTime 晚 60 秒
- **[minor] HTTP 403 处理**
  - 现状：network.rs:438-441 收到任何 451/403 都触发粘性合规停机；rest.rs:446-447 会对每个请求调用这个检查；停机后所有请求被拒，包括撤单（rest.rs:373-374）
  - 覆盖：rest.rs rest_451_and_403_halt_persist_and_stop_all_further_requests（loopback）
  - 缺口：sendorder 文档写明 403 表示账户无权限（code 95，“Account is not permitted to perform the requested trading operation”），不是地域封锁。key 权限或合约开通配置错一次，整个进程就会持久停机，已有挂单只能靠 deadman 撤掉，而且需要人工解除
  - 依据：https://docs.kraken.com/api/docs/futures-api/trading/send-order：403 为 Contract access forbidden，code 95
- **[coverage-gap] POST 参数位置与请求头**
  - 现状：rest.rs:376-393：参数一律放进 URL 查询串；rest.rs:427-433 的 POST 调用 send_empty()，不设 Content-Type
  - 覆盖：loopback 测试只检查请求头部
  - 缺口：指南写 state-changing 调用应把参数放在请求体，API 参考却把 sendorder/editorder/cancelorder 的参数都标为 query，两处文档冲突。代码选的是 query，签名与之一致。空请求体、不带 Content-Type 能否被接受，没有文档依据，需要实连确认
  - 依据：https://docs.kraken.com/api/docs/guides/futures-rest/：“with request parameters submitted in the request body”；send-order 页参数 Location 为 query
- **[coverage-gap] 私有WS open_orders 解码**
  - 现状：private.rs:97-136：没有 order 对象（或没有 qty）的消息直接跳过；qty 当作订单总量，并要求 filled<=total
  - 覆盖：无官方样例 fixture
  - 缺口：文档中撤单或移除增量只带顶层 order_id 和 is_cancel=true，代码会丢掉这条终结信息。qty 文档只写“The quantity of the order”，没说是总量还是剩余量；如果是剩余量，部分成交后 filled>qty 会让解码报错并锁存。cli_ord_id 文档标为 UUID，而本系统的 id 不是 UUID
  - 依据：https://docs.kraken.com/api/docs/futures-api/websocket/open_orders：移除示例为 {"feed":"open_orders","order_id":...,"is_cancel":true,"reason":"cancelled_by_user"}
- **[minor] 错误分类：顶层 error**
  - 现状：outcome.rs:88-92、163-173 只把 apiLimitExceeded 判为未执行，cancelOnly、authenticationError 判为 Unknown
  - 覆盖：outcome.rs kraken_rules
  - 缺口：方向保守，不会造成不安全。但 cancelOnly 文档写明“accepts only cancellations”，被拒的下单会进入 UNKNOWN 并引发对账。反过来，限速页只说会返回 apiLimitExceeded，没有写明订单未被接受，代码注释称其“documented as such”有些过度
  - 依据：edit-order 页 cancelOnly 说明：“The venue is in cancel-only mode and accepts only cancellations until it is lifted”；限速页：“the API will return error equal to apiLimitExceeded”
- **[minor] History 限速头**
  - 现状：rest.rs:453-457 只读取 retry-after 头
  - 覆盖：rest.rs rate_limit_and_ordinary_errors_are_returned_without_halting
  - 缺口：account-log 文档写超限时返回 HTTP 429 和 rate-limit-reset 头，代码忽略这个头，只能按 ThrottlePolicy 的默认间隔退避
  - 依据：https://docs.kraken.com/api-reference/account-history/get-account-log.md：限速返回 429，rate-limit-reset 给出重试前需等待的秒数

未核实：
- docs.kraken.com/api/docs/futures-api/trading/cancel-all-orders-after 与 get-accounts 返回 404，改用 api-reference 镜像页（dead-mans-switch.md、get-wallets.md）；get-order-status 与 get-execution-events 的部分 URL 也是 404，改用 get-specific-orders-status.md 与 account-history/get-execution-events.md
- cliOrdIds 数组的正确序列化方式（JSON 串、逗号分隔或重复键）
- 非 UUID 的 cliOrdId（mm+32hex）能否被 sendorder 接受（文档只写 string，最长 100）
- fills 的 seq 在快照与增量之间是否连续
- open_orders 的 qty 是总量还是剩余量
- fee_paid 的符号语义（文档标 positive，样例为负）
- history 端点的 endpointPath 是否为 /api/history/v3/...（指南样例只有 /api/v3/orderbook）
- 空请求体、无 Content-Type 的 POST 是否被接受
- apiLimitExceeded 对应的 HTTP 状态码（文档没写）
- tickers 的 markPrice 是否按 tick 取整（auto_recovery.rs:358 用 price_decimals 精确解析）
- history 的 since/before 是开区间还是闭区间
- deadman 的最大 timeout 与 triggerTime 的毫秒精度
- batchorder、cancelallorders 生产代码未使用，未审计


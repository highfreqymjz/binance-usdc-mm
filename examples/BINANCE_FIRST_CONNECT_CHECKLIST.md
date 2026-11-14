# Binance USDⓈ-M 首次实网只读验证清单

本清单用于第一次在**有访问权限的机器**上连接 Binance USDⓈ-M（USDC 永续）。已有币安公开行情录制样本。每次验收仍须记录本服务版本、运行主机、接口和结果；账户、费率及私有连接分别核验。

分两部分：

- **第一部分：公开只读。** 不需要账户，不读任何凭据，不发单。第一次连接只做这一部分。
- **第二部分：需要账户。** 只读，但要 API key，与第一部分分开做。`countdownCancelAll`、下单、撤单、改单都是写操作，**不在本清单内**。

文档出处：`crates/exchange-connectors/tests/fixtures/binance/README.md` 列出了每个示例对应的页面。

## 准备

1. 在能直接连到 Binance 的机器上操作。程序收到 451 或 403 会写 `compliance_halt.json` 并拒绝之后的一切请求，不重试。
2. 用 `--state-dir` 指一个专门的空目录，便于检查有没有生成 `compliance_halt.json`。
3. 第一部分不设置任何 Binance key 环境变量。`query instruments | book | mark | server-time` 和公开 `capture` 都不读凭据。
4. 构建：`cargo build --locked --release -p exchange-connectors`，下面的 `BIN` 指 `target/release/exchange-connectors`。
5. 每一步把完整输出存档，记录命令、时间和本机时钟。

---

## 第一部分：公开只读（不需要账户）

统一前缀：`BIN --venue binance --environment live --symbol BTCUSDC`（下文写作 `B`）。如果实际要做的不是 BTCUSDC，就换成那个 symbol。

### P1 服务器时间与本机时钟

- 命令：`B query server-time --state-dir DIR`
- 看什么：`status`、`payload.serverTime`；命令前后各记一次本机 UTC 毫秒时间。
- 预期：`status` 为 200，`payload` 形如 `{"serverTime": 1499827319559}`（只有这一个字段）。
- 判定：`serverTime − 本机收到时间` 和 `serverTime − 本机发出时间` 这两个差都在 ±`server_uncertainty_ms` 之内，并且大于 −1000 ms，否则通过不了。driver 启动时做的就是这项检查：本机时钟不能比服务器快 1 秒以上，也不能比它慢一个 recvWindow（5000 ms）。不满足先校时（NTP），不要调大 `server_uncertainty_ms` 来凑。
- 同时看 `counters`：应有 `x-mbx-used-weight-1m`，而且是整数。没有就说明响应头名字或大小写和文档不一致，第 P2、P8 项都不能判通过。

### P2 exchangeInfo 与合约规则

- 命令：`B query instruments --state-dir DIR > info.json`
- 在 `payload.symbols` 中找 `symbol == "BTCUSDC"`，逐项核对：

| 字段 | 预期 | 不符时 |
|---|---|---|
| 同名 symbol 条数 | 恰好 1 | 拒绝启动 |
| `contractType` | `PERPETUAL` | 拒绝启动 |
| `status` | `TRADING` | 拒绝启动 |
| `quoteAsset` / `marginAsset` | `USDC` / `USDC` | 拒绝启动 |
| `underlyingType` | `COIN` | 拒绝启动 |
| `timeInForce` | 包含 `GTX` 和 `IOC` | 有 post-only / IOC 能力时拒绝启动 |
| `orderTypes`（小写 o、复数） | 包含 `LIMIT`；配了市价减仓还要有 `MARKET` | 拒绝启动 |
| `PRICE_FILTER.tickSize/minPrice/maxPrice` | 记录实际值 | 与绑定的 `units.price_decimals/tick`、`min_price/max_price` 不同就拒绝启动 |
| `LOT_SIZE.stepSize/minQty/maxQty` | 记录实际值 | 同上（`quantity_decimals/lot`、`min_quantity/max_quantity`） |
| `MARKET_LOT_SIZE` | 记录实际值；`stepSize` 应等于 `LOT_SIZE.stepSize` | 配了 `market_limits` 时必须相同 |
| `MIN_NOTIONAL.notional` | 记录实际值（文档示例是 `"5.0"`） | 与 `min_notional_product_atoms` 不同就拒绝启动 |
| `PERCENT_PRICE.multiplierUp/Down/multiplierDecimal` | 记录实际值 | 与绑定的 `price_band` 不同（或一边没有）就拒绝启动；内核按官方标记价在发送前扣住越界报价，安全余量 `core.price_band_gate.safety_margin_bp`（默认 10 bp） |
| `MAX_NUM_ORDERS.limit` | 记录实际值（文档示例是 200） | 配置的 `core.maximum_orders` 超过它就拒绝启动（对账恢复时检查）。它按账户和合约计数，含条件单；同一账户上别的程序挂的单也占用这个额度，这一点程序查不到，要人工确认 |

- 注意：`examples/binance-service.json` 里的网格（价格 1 位小数、tick 5、数量 3 位小数）是**合成值**。必须按上表的实际值重写 `binding.contract.limits`（`binding` 和 `core` 两处）。
- 顶层 `rateLimits`：记录每一条的 `rateLimitType / interval / intervalNum / limit`。文档示例只有 `REQUEST_WEIGHT 1 MINUTE 2400` 和 `ORDERS 1 MINUTE 1200`。看实网有没有 `ORDERS 10 SECOND`（常见为 300），按实际值配置预算维度 `x-mbx-used-weight-1m`（60000 ms）、`x-mbx-order-count-10s`（10000 ms）、`x-mbx-order-count-1m`（60000 ms）。
- 判定：把 `info.json` 交给 `instrument::validate` 的离线测试（或在 recovery 里），用更新后的绑定跑，必须通过。

### P3 REST 深度快照

- 命令：`B query book --state-dir DIR`（`limit=1000`，权重 20）
- 预期：`payload` 有 `lastUpdateId`（整数）、`E`、`T`、`bids`、`asks`。每档是 `["价格","数量"]` 字符串对，买盘降序，卖盘升序，最多各 1000 档。
- 判定：
  - 每个价格都是 tickSize 的整数倍，每个数量都是 stepSize 的整数倍。否则 P2 的网格不对。
  - 最优买价 < 最优卖价。
  - 本次 `counters.x-mbx-used-weight-1m` 比 P1 时大约多 20（同一分钟内）。

### P4 标记价格（REST）

- 命令：`B query mark --state-dir DIR`（`/fapi/v1/premiumIndex`）
- 预期：`payload.symbol == "BTCUSDC"`，`markPrice`、`indexPrice` 是正的十进制字符串。
- 判定：`markPrice` 落在 P3 的买一和卖一附近（相差不超过 PERCENT_PRICE 的范围）。

### P5 公开 WebSocket：两条路由与快照衔接（约 2 分钟）

- 命令：`B capture --seconds 120 --reconnects 0 --output pub.ndjson --state-dir DIR`
- 背景：Binance 把高频数据（depth、bookTicker）放在 `wss://fstream.binance.com/public`，常规数据（aggTrade、markPrice）放在 `/market`。没有路由前缀的连接只能收到 public 数据。程序同时开两条连接：
  - `/public/stream?streams=btcusdc@depth@100ms/btcusdc@bookTicker`
  - `/market/stream?streams=btcusdc@aggTrade/btcusdc@markPrice@1s`
- 逐项检查 `pub.ndjson`：
  1. 没有 `"kind":"disconnect"` 记录。如果有，看 `payload.reason`：握手 HTTP 状态非 101，通常说明路由路径和文档不一致，这是最需要先查清的一项。
  2. 第一条 `public` 记录是 REST 快照（`raw` 里有 `lastUpdateId`）。
  3. 之后的记录都是组合流封装 `{"stream":"…","data":{…}}`，`stream` 依次能看到 `btcusdc@depth@100ms`、`btcusdc@bookTicker`、`btcusdc@aggTrade`、`btcusdc@markPrice@1s` 四种。**四种都要出现。** 少了 markPrice 或 aggTrade，说明 `/market` 路由没收到数据。
  4. `markPriceUpdate` 大约每秒一条：120 秒内应有 110 到 130 条。
  5. 每条 `data` 里有 `"st": 1` 或者没有 `st`。出现其他值要报告。
  6. 快照衔接：第一条被采用的 depthUpdate 满足 `U ≤ lastUpdateId ≤ u`；更早的（`u < lastUpdateId`）被丢弃。之后每条的 `pu` 等于上一条的 `u`。
  7. bookTicker 的 `u` 可以和 depth 的 `u` 不同步。它不参与盘口衔接，也不能让盘口失效。
- 离线判定：用逐事件 Session 诊断入口回放 Capture 记录。按实际网格单位执行：`cat pub.ndjson | cargo run --release --example market_replay -- replay --symbol BTCUSDC --price-decimals <价格小数> --quantity-decimals <数量小数> --tick <tick原子数> --lot <lot原子数> --wal /tmp/replay-check.wal --samples /tmp/replay-check-samples.ndjson --summary /tmp/replay-check-summary.json > /tmp/replay-check-events.ndjson`。逐条检查输出 `result` 与 `book` 状态；不得有非预期拒绝或 `BookInvalid`，深度增量数量应与有效 depthUpdate 一致。该入口逐事件经过生产 Session，但不加载模型 Release、不输出 QVI 决策，也不代表含订单生命周期的完整 Replay；后者尚未实现。
- 同时检查：没有生成 `compliance_halt.json`。

### P6 心跳与安静期（至少 15 分钟）

- 命令：`B capture --seconds 900 --reconnects 0 --output hb.ndjson --state-dir DIR`
- 背景：服务器每 3 分钟发 ping，10 分钟内收不到 pong 就断开。程序收到 ping 自动回 pong，自己每 15 秒发一次 ping。
- 判定：
  - 全程没有 `disconnect`（至少要跨过 5 次服务器 ping）。
  - `public_heartbeat` 记录（我方 ping 的 pong）大约每 15 秒一条，两条连接各一套。
  - 没有 `websocket heartbeat timeout`。如果出现，说明某条路由在 45 秒内一帧都没有；`/market` 上 markPrice@1s 本应每秒一帧。

### P7 24 小时轮换（可选，长跑）

- 命令：`B capture --seconds 86400 --reconnects 3 --output day.ndjson --state-dir DIR`
- 背景：文档规定单个连接只有 24 小时有效。程序在 23 小时 30 分主动断开、重连并重新取快照。
- 判定：
  - 约 84600 秒处恰好有一条 `disconnect`，原因是 `planned Binance connection rotation`。紧接着是 `connection` 加 1 的新快照，以及两条路由的新数据。
  - 在这之前没有服务器主动关闭（`websocket closed`）。如果有，记下发生时刻：可能说明实际有效期比文档短。

### P8 限速响应头

- 在 P1 到 P4 的输出里看 `counters`：
  - 每个响应都有 `x-mbx-used-weight-1m`，值单调不减，跨整分钟时会归零。
  - 公开接口没有 `x-mbx-order-count-*`，这是预期的。下单响应才有，它属于第二部分之后的写操作阶段。
- 判定：头名小写后与 `x-mbx-used-weight-1m` 完全一致，值是整数。窗口后缀（`1m`、`10s`）与 P2 的 `rateLimits` 对得上。
- 不要故意触发 429/418。

### P9 Demo 环境（如要用）

- 把 `--environment live` 换成 `demo`（主机是 `demo-fapi.binance.com`、`demo-fstream.binance.com`），重做 P1 到 P5。
- 需要确认：demo 是否支持 `/public`、`/market`、`/private` 这三种路由前缀。离线无法确定；如果不支持，P5 会在握手时失败。

---

## 第二部分：需要账户（只读，不下单）

前提：第一部分全部通过。key 只给“读取”权限，并绑定 IP 白名单。key 只通过环境变量传入，不写进任何文件或命令行。

### A1 账户模式（accountConfig）

- 命令：`B query account-config --state-dir DIR`（`GET /fapi/v1/accountConfig`，权重 5）
- 预期：`canTrade: true`、`dualSidePosition: false`（单向持仓）、`multiAssetsMargin: false`（单资产保证金）。
- 判定：任何一项不符，recovery 都会拒绝。先在网页端把账户改成单向持仓、单资产模式，再查一次。

### A2 合约保证金设置（symbolConfig）

- 命令：`B query symbol-config --state-dir DIR`（`GET /fapi/v1/symbolConfig?symbol=BTCUSDC`）
- 预期：结果是数组，其中恰好一条 `symbol == "BTCUSDC"`，`marginType == "ISOLATED"`，`isAutoAddMargin == false`。记下 `leverage` 和 `maxNotionalValue`。
- 判定：不符就拒绝。另外核对 `maxNotionalValue ≥` 配置允许的最大名义价值。

### A3 实际费率（commissionRate）

- 命令：`B query commission --state-dir DIR`（权重 20）
- 预期：`makerCommissionRate`、`takerCommissionRate` 是十进制小数字符串，例如 `"0"`、`"0.0004"`，做市返佣档可能是负数（−0.00001 到 −0.00005）。
- 首版生产准入要求账户实际 maker 费率恰为零且处于有效期内。非零或未知时停止新增风险；下面的 recovery 比较只是现有代码的一项检查。
- 判定：按“费率 × 10⁷ = millibp”换算，例如 0.0004 → 4000、−0.00001 → −100。配置的 `maker_fee_millibp` 和 `taker_fee_millibp` 都必须 ≥ 账户实际值，否则 recovery 拒绝。示例里的 maker 0 / taker 4000 只是示例，必须换成这里查到的值，并更新 `source`。如果费率精度细于 1/1000 bp（小数点后超过 7 位），程序会拒绝，需要报告。

### A4 持仓与账户（v3）

- `B query positions --state-dir DIR`（`/fapi/v3/positionRisk?symbol=BTCUSDC`）
  - 文档写明 v3 只返回有持仓或挂单的交易对。空仓且无挂单时预期是空数组 `[]`，程序按空仓处理；如果实际返回 `positionAmt` 为 `"0"` 的一行，也按空仓处理。两种情况都要记录下来。
  - 有这一行时：`positionSide == "BOTH"`，`marginAsset == "USDC"`，`positionAmt`、`entryPrice` 是十进制字符串。`isolatedWallet` 不再参与对账。
- `B query account --state-dir DIR`（`/fapi/v3/account`）
  - 预期：`positions` 中除 BTCUSDC 外的 `positionAmt` 全为 0。这个响应里没有 `canTrade` 和 `multiAssetsMargin`，这两项已改由 A1 提供。
  - `assets` 中恰好一条 `asset == "USDC"`，带 `walletBalance`、`marginBalance`、`availableBalance`。程序拿 `walletBalance − 持仓 × entryPrice` 与账本现金比较，所以空仓时 `walletBalance` 应等于配置里的 `initial_cash`（按 money_decimals 换算），之后的差额必须能由成交、资金费、划转、返佣等收入记录逐笔解释。对不上时 recovery 报 `equivalent_cash_difference` 并保持停止新增。
- `B query open-orders --state-dir DIR`：预期返回空数组 `[]`。账户必须专用，不能有外部挂单。

### A5 用户数据流（listenKey）

- 命令：`B capture --private --seconds 2400 --reconnects 0 --output priv.ndjson --state-dir DIR`（40 分钟）
- 看什么：
  1. 程序先 `POST /fapi/v1/listenKey`，然后连接 `wss://fstream.binance.com/private/ws/<listenKey>`。握手成功后有一条 `private_ready`。
  2. 第 30 分钟左右程序会 `PUT /fapi/v1/listenKey` 续期。续期失败（例如 -1125）会断开，原因会写进 `private_disconnect` 记录。
  3. 空闲账户的私有流可能长时间没有事件，只有 pong（`private_heartbeat`）。
- 判定：40 分钟内没有 `private_disconnect`；`priv.ndjson` 里不出现 listenKey 以外的任何凭据内容。
- 需要确认：私有连接上收到的帧是不是**裸事件**（`{"e":…}`），不是 `{"stream":…,"data":…}` 封装。两种代码都能处理，但要记录下来。

### A6 listenKey 过期（可选）

- 方法：不续期等它过期。需要单独写脚本：只 `POST` 一次 listenKey，然后用 `capture` 以外的方式连接；或者在 A5 期间用另一个只读脚本 `DELETE` 该 key。
- 预期：收到 `{"e":"listenKeyExpired","E":…,"listenKey":"…"}`。程序会把它当作订阅结束：断开连接，记一条 `private_disconnect`。服务模式下随后触发账户对账（Trip `private_connection_lost`），不会悄悄继续运行。
- 判定：`private_disconnect` 的 `reason` 是 `subscription expired or rejected`。

### A7 不在本清单内（写操作，另行审批）

- `POST /fapi/v1/countdownCancelAll`（会改变账户状态；回执应为 `{"symbol":"BTCUSDC","countdownTime":"<毫秒数>"}`，字符串或数字都可以）。
- 任何下单、撤单、改单，以及 `ORDER_TRADE_UPDATE`、`ACCOUNT_UPDATE` 的真实帧采集。这些要在写操作阶段，用最小名义价值单独审批后再做。

---

## 结果记录

每一项写清“通过 / 不通过 / 未做”，附上实际值和输出文件名。任何“不通过”都先交统筹裁决，不要在实网上边试边改。

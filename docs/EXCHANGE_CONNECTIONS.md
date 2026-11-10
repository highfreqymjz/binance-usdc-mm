# Kraken / Binance 连接层

2026-11-08，本地实现，待审核。统一入口是 `exchange-connectors`；依赖同一份 `mm-core`，没有复制交易策略。

## 可直接使用

```sh
cargo build -p exchange-connectors

# 正式环境只读公共查询，不需要 API key。
cargo run -p exchange-connectors -- --venue kraken --environment live --symbol PF_XBTUSD query instruments
cargo run -p exchange-connectors -- --venue binance --environment live --symbol BTCUSDC query instruments

# 5 秒公开盘口采集。输出必须是不存在的新文件。
cargo run -p exchange-connectors -- --venue kraken --environment live --symbol PF_XBTUSD capture --seconds 5 --output /tmp/kraken-book.ndjson
cargo run -p exchange-connectors -- --venue binance --environment live --symbol BTCUSDC capture --seconds 5 --output /tmp/binance-book.ndjson

# 完全离线、可重复的两所回放。
cargo run -p exchange-connectors -- --venue kraken --symbol PF_XBTUSD replay --input examples/kraken-connection.ndjson --binding examples/kraken-connection.json --output /tmp/kraken-facts.ndjson
cargo run -p exchange-connectors -- --venue binance --symbol BTCUSDC replay --input examples/binance-connection.ndjson --binding examples/binance-connection.json --output /tmp/binance-facts.ndjson
```

`--environment` 默认 `demo`，不会因 demo 不可达自动切换实盘。`--timeout-ms` 和 `--maximum-bytes` 约束请求。`capture` 支持 `--reconnects`，指数退避有上限；断线记录进入归档，下一连接必须重建盘口。Kraken 使用 WS 原生快照和逐条序号；Binance 先开 WS 再读 REST 快照，用 U/u 桥接，随后检查 pu。

归档保留 venue/environment/symbol、连接 epoch、单次采集的单调接收时钟、原始 JSON 文本及解析后的 payload。回放核对 raw/payload 一致性，原文 hash 进入规范化事实。不要拼接不同采集进程的时钟当成同一个时钟。输出权限为 0600；不会覆盖旧文件。读取每条回放记录有字节上限。

`replay --wal PATH` 可将公共事实交给现有 `mm-core` WAL，校验市场和规则身份并从 WAL 的 source/epoch 接续；它不会伪造账户健康或解锁交易。示例绑定仅为合成离线规则，全部交易能力关闭，不能当成真实账户配置。

## 私有连接

从密钥管理器注入 `KRAKEN_API_KEY` / `KRAKEN_API_SECRET` 或 `BINANCE_API_KEY` / `BINANCE_API_SECRET`。Kraken 使用 **Futures** 密钥及 base64 secret，不能用 Spot 密钥替代。不要把密钥写进示例、命令行参数、归档或 Git。

```sh
cargo run -p exchange-connectors -- --venue kraken --environment live --symbol PF_XBTUSD query account
cargo run -p exchange-connectors -- --venue kraken --environment live --symbol PF_XBTUSD query positions
cargo run -p exchange-connectors -- --venue kraken --environment live --symbol PF_XBTUSD query open-orders
cargo run -p exchange-connectors -- --venue kraken --environment live --symbol PF_XBTUSD query fills
cargo run -p exchange-connectors -- --venue kraken --environment live --symbol PF_XBTUSD capture --private --seconds 60 --output /tmp/kraken-private.ndjson
```

Binance 使用相同命令，将 venue 和 symbol 替换为 `binance` / `BTCUSDC`。支持按 `--client-id` 查询单个订单。Kraken 私有 WS 做 challenge 签名后订阅 fills/open_orders/open_positions/balances；Binance 创建 listenKey、每 30 分钟续期并检测过期。鉴权响应可能回显密钥/签名，因此不会归档它们。HTTP 不跟随重定向，不自动重试交易请求，不把带签名 URL 放进错误消息。

私有 REST 查询返回带状态的原始证据；单次 fills 查询**不是完整历史**。`private::decode` 输出精确成交、已知订单字段及原文；无法换算到记账币的手续费保留未知。`FillRegistry` 将外部成交 ID 稳定映射到内核 ID，检测碰撞，重放重复成交由共享账本去重。它必须随检查点保存或由完整原始归档重建。

## 内核发送接口

`execution::Binding` 绑定交易所、环境、账户、产品、完整规则及部署标识；`instrument::validate` 检查公开合约身份/网格/乘数，不从公开信息猜账户保证金或费率。Kraken 当前限定 PF 线性永续，Binance 限定 USDC 永续。

`execution::prepare` 可离线检查 Post/Cancel/Amend/Reduce 编码。内核动作的 tick/lot 数转换为精确十进制；Kraken 改单显式使用 `qtyMode=ABSOLUTE`，避免默认剩余量语义。Post 使用 Kraken `post` / Binance `LIMIT+GTX`，reduce-only 使用 IOC 或各所 MARKET 编码。Kraken `mkt` 带交易所价格保护，不能解释为保证全部退出。

唯一公开的订单网络发送入口是 `execution::dispatch`，具体 Sender 私有。发送前检查完整规则和持久命令，持久化不可变 adapter binding，再调用共享 `mm-core::handoff` 的预算、WAL、期限和 fencing 门。不同环境/部署不能复用同一 WAL 发送。HTTP/传输失败保留 UNKNOWN，429/418/apiLimitExceeded 冻结请求；未知 Retry-After 不推测恢复时刻。HTTP 成功只记录传输证据，不当作账户确认。

The legacy executable entry points have been removed. Historical lifecycle and wire regression fixtures now live exclusively in `tests/legacy-regression`, an unpublished library with no binaries. The clean duplicate main worktree was removed through Git; its main branch history remains available.

## 验收边界

这次完成的是连接、认证、采集、规范化与共享发送适配。**不是已验收的全自动实盘系统**：账户规则核验、完整历史分页与私有流重叠对账、命令级证据确认、持续 QVI 调度、deadman 实际续期和独立 watchdog 仍按系统设计逐项验收。诊断查询/采集不是生产共享请求预算调度器，不应绕过正在运行的交易进程单独消耗同一账户额度。未经确认的原生动作能力必须保持关闭。

2026-11-08 本机只读结果：Kraken live instruments 200；新 CLI 成功采集约 5 秒，规范化为 1 个快照 + 3,924 个连续增量，0 个无效盘口。Kraken demo instruments 返回 301 到官网；Binance demo exchangeInfo 返回 451。两者均没有绕过限制或自动切换环境。未使用真实账户凭据，私有在线与执行在线均待验收。

## 协议来源

- [Kraken Futures REST 签名](https://docs.kraken.com/exchange/guides/futures/rest)
- [Kraken Futures book](https://docs.kraken.com/api/docs/futures-api/websocket/book/)
- [Kraken 下单](https://docs.kraken.com/api-reference/order-management/send-order)
- [Kraken 改单及 qtyMode](https://docs.kraken.com/api-reference/order-management/edit-order)
- [Kraken 私有成交](https://docs.kraken.com/exchange/api-reference/futures-websocket/fills)
- [Kraken 私有订单](https://docs.kraken.com/exchange/api-reference/futures-websocket/open_orders)
- [Binance WS public/market/private 路由](https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/websocket-market-streams/Connect)

## 2026-11-09 implementation increment

The earlier backlog paragraph above is superseded for the following library capabilities:

- `account::decode`: exact independent account valuation for supported dedicated linear accounts; rejects unsupported collateral, hedge mode and unverifiable margin configuration.
- `history::Pager`: bounded Kraken execution-token/account-log-ID pagination and Binance trade/income pagination; detects repeated cursors and records page proofs. Completion covers the requested retained interval, not unbounded history.
- `Session::public/private`: canonical evidence ingestion through the shared core WAL; private disconnects, missing snapshots and gaps latch recovery.
- `Session::confirm_order/recover`: command-specific order evidence and explicit history/private-overlap reconciliation. Missing orders never prove rejection; incomplete coverage never unlocks trading.
- `service::query/history_page/renew_deadman`: durable request admission and fencing shared with order execution. Configure explicit `query` and `deadman` request costs. Renewal confirmation and response hash commit atomically. Kraken cancellation scope is account-wide and requires a dedicated verified account.
- `Session::step`: shared scheduler submission, deadman renewal, expiry and emergency plan execution. Account/model refresh work is returned to the host; it cannot manufacture calibration or healthy account facts.

Real private-account connectivity, trading acceptance and deployment of an independent watchdog process remain unverified. No real order was submitted during development.


## 2026-11-09 unified service and cleanup

`cargo run -- --venue kraken --symbol PF_XBTUSD serve --config examples/kraken-service.json` starts the unified evidence service; the corresponding Binance configuration uses `BTCUSDC`. `--seconds N` bounds a smoke run. Without it the process runs until the configured stop file appears. After removing the stop file, `--resume` reopens the original core and evidence WALs and checks their binding identity.

Both public/private workers share one monotonic origin. A bounded channel feeds one WAL/core writer; overflow fails closed. The writer durably records original frames before canonical application. Book invalidation requests a fresh subscription; private gaps invalidate health and request reconnection. Backoff is bounded and interruptible. Shutdown invalidates connection health, and restart never assumes the account is reconciled.

This is a continuous evidence service. Automatic complete account recovery, order scheduling and a separately deployed watchdog are still integration gaps; `Session` exposes gated APIs for them. `serve` currently does not issue trading orders. Do not interpret synthetic observation-only example configurations as live trading configurations.

## Optional owner control and scheduler driver

`control_socket` enables an owner-only Unix socket (mode 0600). The unified `control --socket PATH` command reads status; `--input REQUEST.json` submits one bounded newline-delimited typed request. Accepted inputs are canonical frames, approved model/account/rule evidence and prepared plans. Direct attempt, initialization and transport-confirmation events are rejected. Each request has byte and total-time bounds; an existing socket is never unlinked during startup.

An optional `execution` object enables the shared `Session::step` driver in the service coordinator. It requires private evidence and a control socket. Fields are `authority`, `owner`, `clock_epoch`, `lease_ms`, `maximum_admission_ms`, and `server_uncertainty_ms`. Values must come from verified deployment clock, request and risk policies; the driver does not verify a configured server clock bound itself. It loads keys from environment, acquires/renews the shared fencing lease, and drives already-admitted commands and deadman work. Missing health, historical coverage, request counter evidence or model permits keeps execution locked. A driver error trips safety and stops the service rather than retrying an uncertain mutation.

Automatic account-history coverage construction, bootstrap counter discovery and a separate watchdog takeover process are not implemented by this service. They remain required work before calling the entire production network system complete. The optional driver connects the existing gated APIs to the coordinator; it does not remove those remaining dependencies.

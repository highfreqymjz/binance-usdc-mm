# 示例配置说明

`kraken-service.json`、`binance-service.json` 是 demo 环境、合成规则的服务示例。`kraken-shadow.json` 是 PF_XBTUSD 真实公开行情的影子观测配置，`binance-shadow.json` 是 BTCUSDC 的对应配置（见下文“Binance 影子配置”）。四者都是纯公开模式：`private=false`，没有 `execution`、`model_release` 和 `control_socket`，交易能力全部关闭。所以它们不读凭据，也不可能发单。

## 纯公开影子模式怎么跑

```sh
cargo build --locked --release --workspace
mkdir -p /tmp/kraken-shadow
target/release/exchange-connectors --venue kraken --environment live --symbol PF_XBTUSD \
  serve --config examples/kraken-shadow.json --seconds 1200
```

- 命令行的 `--venue`、`--environment`、`--symbol` 必须和配置里的 `binding` 一致，否则拒绝启动。
- 不加 `--seconds` 会一直运行。要停机，在另一个终端执行 `touch /tmp/kraken-shadow/stop`。
- SIGTERM（`systemctl stop`、`kill`）和 SIGINT（Ctrl-C）走和 stop 文件相同的受控停机：锁存 `shutdown_requested`，按内核的退出计划撤单，写 `Stopped`。信号处理只置一个标志，服务主循环下一轮读到；第二个信号不改变什么。启动阶段（进入主循环之前）收到信号也一样：WAL 打开（含重放）之后的每一步都先查这个标志，查到后不再建立交易所连接、不发启动请求、不启动行情和私有流，直接走受控停机，写 `Stopped`；有 `execution` 时账户没对过账，所以记为 `clean: false`。WAL 重放本身不会被打断，重放完立即检查。watchdog 等待主进程租约期间收到信号，直接结束，不接管（输出 `took_over: false`）。只有 SIGKILL（`kill -9`）会直接结束进程，这时没有 `Stopped` 记录，挂单交给交易所的 deadman。
- 再次启动前先删掉 stop 文件，然后加 `--resume`，沿用原来的两个 WAL。
- 只连接 `futures.kraken.com` 的公开 WebSocket。
- 合约单位（价格 0 位小数、数量 4 位小数、tick 1、lot 1）取自试运行时 Kraken 公开的 instruments 接口。换合约或长期运行时，用 `deploy/bin/mm-mkconfig.py` 从 `query instruments` 的输出重新生成配置（见 `deploy/README.md`），不要手填。
- 在 Linux 服务器上用 systemd 长期运行，按 `deploy/README.md` 操作。
- 输出位置：
  - 退出时，stdout 打印运行报告（records、failures、shed_records、halted 等）；
  - `/tmp/kraken-shadow/runlog/`：诊断日志，可以丢弃，恢复时不读；
  - `/tmp/kraken-shadow/alerts.jsonl`：告警，每行一个 JSON；
  - `/tmp/kraken-shadow/archive/`：已归档的 WAL 段。
- 磁盘用量（离线估算，按 1200 条/秒）：
  - core WAL 约 38 MB/分钟，evidence WAL 约 31 MB/分钟；
  - 留在原位的部分受检查点和预算约束；
  - `archive/` 会一直增长，直到每个 WAL 达到 `archive_retention.maximum_bytes`（32 GiB），之后删除最旧的段。

## Binance 影子配置（`binance-shadow.json`）

**未经实网验证。** 这份配置从未连过 Binance，只用官方文档示例离线测过。第一次使用前按 `BINANCE_FIRST_CONNECT_CHECKLIST.md` 第一部分逐项核对。

- 与 `kraken-shadow.json` 相同：`environment=live`、`private=false`，没有 `execution`、`model_release`、`control_socket`，所有 capabilities 都是 false，也没有 `fee_schedule`。不读凭据，不可能发单。
- **网格是占位值**（价格 1 位小数、tick 1、数量 3 位小数、lot 1，`mandate.provenance` 里也写明了）。必须先用 `query instruments` 存下 exchangeInfo，再用 `deploy/bin/mm-mkconfig.py` 按 `PRICE_FILTER`、`LOT_SIZE`、`MIN_NOTIONAL` 重写 `binding` 和 `core` 两处的 `limits`：

```sh
B="target/release/exchange-connectors --venue binance --environment live --symbol BTCUSDC"
$B query instruments --state-dir /var/lib/mm/binance-BTCUSDC > info.json
python3 deploy/bin/mm-mkconfig.py --venue binance --symbol BTCUSDC --instruments info.json \
  --example examples/binance-shadow.json --out /var/lib/mm/binance-BTCUSDC
```

- 请求预算的维度直接用 Binance 响应头的名字（小写）：`x-mbx-used-weight-1m`（60000 ms，容量 2400）、`x-mbx-order-count-10s`（10000 ms，300）、`x-mbx-order-count-1m`（60000 ms，1200）。名字里的窗口和 `window_ms` 不一致时拒绝启动。容量取文档示例的 `rateLimits`，以实网 exchangeInfo 的 `rateLimits` 为准。`command_costs` 只是示例：影子模式不发任何下单、撤单或查询命令，这些成本不会被用到。
- 公开流按文档分两条连接（`/public`：depth、bookTicker；`/market`：aggTrade、markPrice），不读凭据。
- 收到 HTTP 451 或 403 时写 `compliance_halt.json` 并拒绝之后的一切请求，不重试。

## 配置项

### 入口

| 配置项 | 默认 | 含义 |
|---|---|---|
| `queue_capacity` | 65536 | stream worker 可以排在服务前面的记录数。按 Kraken 突发量设定（几百毫秒内 3600+ 条）。所有槽位启动时就分配：约 9 MiB，队列满时约 25 MiB。 |
| `maximum_batch_records` | 4096 | 服务每轮最多处理的记录数，处理完再服务模型、driver 和控制口。这样深队列不会拖延 deadman 和撤单。 |
| `ping_interval_ms` / `silence_timeout_ms` | 15000 / 45000 | 客户端 ping 间隔，以及连接无任何入站帧多久判为已断开。`core.safety_policy.health_ttl_ms` 必须大于 ping 间隔。 |
| `reconnects` / `reconnect_reset_after_ms` | 示例 100 / 300000 | `reconnects` 是“连续不稳定连接”的上限，不是进程生命周期内的总次数。一条连接拿到快照（私有流：订阅就绪）后稳定运行至少 `reconnect_reset_after_ms`（必须大于 0），计数清零；不足这个时长就断开的连接（包括立即失败的连接）各计 1 次，超过 `reconnects` 时 worker 以错误退出（runlog `stream_worker_exhausted`、fault 告警），服务停止。Binance 23 小时 30 分的主动轮换不计数、不退避，立即重连，runlog 记 `connection_rotated`。公开流过载后的重订阅也不计数，由 `public_overload` 的窗口限制；其它原因的重订阅（盘口失效、时钟跳变、私有 apply 失败、投递超时）照常计数。连接编号单调递增，与这个计数无关。 |
| `public_overload.maximum` / `window_ms` | 3 / 300000 | 公开流过载时：丢掉积压，盘口失效，从快照重订阅。窗口内超过 `maximum` 次就停机。 |
| `clock_jump.maximum_skew_ms` / `maximum_loop_gap_ms` | 2000 / 10000 | 服务时钟是单调钟，主机睡眠时（macOS、Linux）不走。每轮比较单调钟和墙钟：两者推进相差超过 `maximum_skew_ms`，或一轮超过 `maximum_loop_gap_ms`，就视为时钟跳变：丢弃排队的公开积压（计入 `shed_records`，不算过载），盘口失效并从快照重订阅，私有连接重建并重新对账，内核丢弃健康状态和已确认的 deadman（视为交易所侧可能已过期，发单前必须重新续期）。写 runlog `clock_jump` 和告警 `clock_jump`。 |
| `public_overload.maximum_backlog_ms` | 5000 | 公开记录排队超过这个时长也算过载。有 `execution` 时改用 `execution.recovery.health_ttl_ms`。 |

### WAL

| 配置项 | 默认 | 含义 |
|---|---|---|
| `wal_group_commit` | 开，1024 条 / 5 ms | 公开行情记录按批 fsync。订单、撤单、deadman、查询之前的记录仍然立即 fsync。积压时 5 ms 的年龄上限让 fsync 成为主要开销：离线基准（20 万条 PF_XBTUSD 实录帧，本机 macOS）默认配置约 2.0 万条/秒，`maximum_age_ms` 设为 50 约 4.3 万条/秒；代价是崩溃时最多丢失约 50 ms 尚未 fsync 的公开行情记录（任何发送都不依赖它们）。 |
| `core_wal_segment_bytes` / `evidence_wal_segment_bytes` | 不分段 | 按这个大小把 WAL 分段。不分段就无法归档。 |
| `core_wal_checkpoint.enabled` | 开 | 写内核状态检查点。恢复时从最新一个验证通过的检查点开始，只重放它之后的记录。 |
| `core_wal_checkpoint.every_records` / `every_bytes` | 200000 / 64 MiB | 达到任一条件就写一个检查点。 |
| `core_wal_checkpoint.retained` | 2 | 保留的检查点数。只有最旧的保留检查点已覆盖的封存段才会移入 `archive/`。 |
| `core_wal_checkpoint.maximum_bytes` | 16 MiB | 单个检查点文件的上限，超过就不写（记 `core_checkpoint_failed`，WAL 继续增长直到预算，失败安全）。检查点文件计入 `maximum_core_wal_bytes`：保留的、被隔离的，再加一个写入中的临时文件。配置校验按 `(retained + 2) × maximum_bytes` 估算。 |
| `evidence_wal_retained_segments` | 全部保留 | 除段 0 和当前段之外，原位保留的封存 evidence 段数。更旧的移入 `archive/`。 |
| `archive_retention.maximum_bytes` / `maximum_segments` | 不限 | 每个 WAL 的归档上限，超过后删除最旧的段，每次删除都写入 runlog。同一段的所有文件（原段、压缩后的 `.seg000003.gz` 之类、`.conflict<n>` 副本）一起计数、一起删除。core 段删除前，内核核对至少 `retained` 个已对本链验证过、覆盖全部已归档记录的检查点仍在磁盘上且能通过校验；不满足就不删（runlog `archive_prune_withheld`）。 |
| `archive_compression` | 关（`null`） | 可选：每个新归档的段交给本地命令离线压缩，例如 `{"command": ["/usr/bin/gzip", "-f"], "timeout_ms": 120000}`。argv 直接执行，不经 shell，程序必须是绝对路径，环境变量只保留 `PATH`，段路径追加为最后一个参数；单独线程逐个执行，超时 kill（上限 600000 ms）。结果写 runlog `archive_compressed` / `archive_compress_failed`；失败时段保持原样。停机时只等正在执行的那一个，排队的跳过。全量重放前压缩过的段要先解压回原名。 |
| `maximum_core_wal_bytes` / `maximum_evidence_wal_bytes` | 1 GiB | 原位 WAL 的字节预算。core 到软水位时锁存 `wal_budget`，不再增加风险；到保留区时停止公开观测。 |

### 检查点与归档的自动清理

- 写到一半被 kill 留下的 `<wal>.ckpt<序号>.tmp`：持有 WAL 写锁的服务在 resume 和每次写检查点前删除。只删本 WAL 的；正被别的写入者（如离线 `wal-checkpoint`）加锁的临时文件不删。删除写 runlog `checkpoint_temporary_removed`。
- resume 时校验失败的检查点改名为 `*.rejected`（已存在则 `.rejected.<n>`），以后不再尝试，写 runlog `checkpoint_quarantined`。状态结构版本不同的检查点不隔离（见下文“升级”）。
- 归档时 `archive/` 已有同名段：内容相同视为已归档，删除原位副本（`archive_already_archived`）；内容不同则以 `.conflict<n>` 后缀另存，两份都保留（`archive_name_conflict`）。不再因此反复失败。

### 诊断和告警

| 配置项 | 默认 | 含义 |
|---|---|---|
| `runlog` | 关（`null`） | 诊断日志目录及其上限。 |
| `alerts` | 关（`null`） | 本地告警出口，见下文。 |
| `alerts.file` | — | 告警文件，每行一个 JSON，字段有 `kind`、`reason`、`wal_seq`、`venue`、`symbol`、`initial`。`kind` 取 `halt`、`fault`、`overload`、`wal_budget`、`reconciliation`、`stop_exit`、`service_error`、`unclean_restart`、`clock_jump`、`cooldown_cleared`、`fee_schedule_expired`（服务器时钟偏移走 `halt`，原因 `server_clock_offset`）。启动时打不开这个文件就拒绝启动。 |
| `alerts.command` | 不执行 | 可选的本地命令，写成 argv 数组，第一个元素必须是绝对路径。不经过 shell，环境变量只保留 `PATH`，每条告警写到它的 stdin。命令失败不影响主流程。 |
| `alerts.command_timeout_ms` | 5000 | 命令超时，超时后 kill。上限 60000。 |
| `alerts.queue_capacity` | 1024 | 待写告警数，满了就丢弃并计数。 |

### 内核

| 配置项 | 默认 | 含义 |
|---|---|---|
| `core.fee_gate.enabled` / `safety_margin_millibp` | 开 / 100 | 半价差必须盖住 maker 费加安全边际，单位是 1/1000 bp。激活报价时检查，发送前再查一次。发送前不满足就撤回，不发送。 |
| `core.fee_gate.adverse_selection` | 无（不挂单） | 逆向选择准入表（审计 C3），由 `markout-estimate` 生成（`gate` 字段），带估计文件的 sha256。半价差 + 该报价所在格子（方向、相对本侧最优价的 tick 数、买一卖一价差、盘口不平衡分箱）的成交后位移保守下界，必须严格大于 maker 费加安全边际；没有表、或报价所在格子不在表里，一律不挂。示例配置都没有这张表，所以按示例配置运行不会挂单。模型发布包若记了逆向选择，内核装载时要求两边的估计哈希相同。 |
| `binding.contract.price_band`（只有 Binance） | 示例为文档值 1.1500 / 0.8500 / 4 | 交易所 `PERCENT_PRICE` 价格保护：买单价格不得高于 `markPrice × multiplierUp`，卖单价格不得低于 `markPrice × multiplierDown`。字段为 `multiplier_up`、`multiplier_down`（按 `multiplier_decimals` 位小数的整数）。恢复时与 exchangeInfo 逐项比对，不同（包括一边有一边没有）就拒绝启动；Kraken 合约不能配置。`binding` 与 `core` 两处必须一致。`mm-mkconfig.py` 从 exchangeInfo 生成。 |
| `core.maximum_orders`（Binance） | 示例 100 | 同时未终结的订单数上限。对账恢复时与 exchangeInfo 的 `MAX_NUM_ORDERS.limit`（每个账户在该合约上的挂单上限，含条件单）比较，超过就拒绝启动；交易所没有列出这个过滤器时不比较。 |
| `core.price_band_gate.safety_margin_bp` / `maximum_mark_age_ms` | 10 / 3000 | 合约有 `price_band` 时，新挂单和改单在激活、调度和发送前都按官方标记价检查：买价须不高于 `mark × up × (1 − 余量)`，卖价须不低于 `mark × down × (1 + 余量)`，全部是精确整数运算。标记价不存在或比当前时刻早超过 `maximum_mark_age_ms`（Binance 标记价流每秒一条）时同样扣住。扣住的报价不发送：未激活的等到过期作废，已准备的撤回（`WithdrawUnsent`）。撤单和减仓不受影响。余量须小于 10000，标记价时限须大于 0。 |
| `binding.contract.fee_schedule`（`binance-service.json`） | maker 0 / taker 4000 millibp | 只是示例：USDC 永续当前促销费率（maker 0、taker 4 bp），交易所随时可改；做市返佣档是负的 maker 费（−0.1 到 −0.5 bp，即 −100 到 −500 millibp）。实盘必须换成该账户 `GET /fapi/v1/commissionRate` 的实际费率：恢复时若配置的 maker 或 taker 低于账户实际值就拒绝；启动时费率表不在有效期内也拒绝。运行中服务每轮按墙钟检查一次：过了 `expires_ms`（或墙钟回退到 `effective_ms` 之前）时，新报价被扣住（走模型不可用的路径：未发送的报价和改价作废），已挂的报价经撤单通道撤掉（只撤单，不减仓，不锁存 halt），runlog 记 `fee_schedule_expired`，告警 `fee_schedule_expired`。本次运行内不再恢复，模型输入恢复也不重新预热；换上有效的费率表重启后才恢复。`binding` 与 `core` 两处必须一致。 |
| `core.requests.budget.limits` 中以 `x-mbx-` 开头的维度 | 示例未配置 | Binance 响应头 `X-MBX-USED-WEIGHT-1M`、`X-MBX-ORDER-COUNT-10S`、`X-MBX-ORDER-COUNT-1M` 按同名（小写）维度计入预算，只会抬高已用量。维度的 `window_ms` 必须等于头里的窗口（10s = 10000、1m = 60000），否则拒绝启动。 |
| `core.requests.command_costs` 中的流请求种类 | `kraken-demo-execution.json`：`ws_connect`、`ws_message` 各 1 | 配了 `execution` 时，流 worker 的每次建连（`ws_connect`）、每条发出的消息（`ws_message`，含 ping 和 Kraken 的订阅）、Binance 的 listenKey 创建和续期（`listen_key`）以及 depth 快照（`public_read`）都要经过请求预算准入。缺少对应成本时每条连接都在第一次准入失败，所以启动时拒绝：Kraken 要求 `ws_connect`、`ws_message`，Binance 另要求 `public_read`、`listen_key`。 |
| `core.requests.budget.throttle.margin_ms` / `maximum_ms` | 5000 / 259200000（3 天） | 限速响应（HTTP 429、418，Kraken `apiLimitExceeded`，Binance -1003/-1015）的冷却，见下文“限速冷却”。`maximum_ms` 必须不小于最长预算窗口加 `margin_ms`，否则拒绝启动。 |
| `core.safety_policy.countdown_ms` / `delivery_budget_ms` / `renewal_interval_ms` | 示例 10000 / 100 / 3300（纯公开示例，不发续期）；`kraken-demo-execution.json` 为 10000 / 500 / 3100 | 交易所侧 deadman：Binance `POST /fapi/v1/countdownCancelAll`（`countdownTime` 毫秒，文档权重 10），Kraken `cancelallordersafter`（`timeout` 整秒）。续期在上一次尝试（不论确认还是丢失）之后 `renewal_interval_ms` 到期，与是否还在报价无关；省略时取 `(countdown_ms − delivery_budget_ms) / 3`。启动时要求 `3 × renewal_interval_ms + delivery_budget_ms ≤ countdown_ms`，即连续丢失 2 次续期后，第 3 次重试只要在交付期限内确认，就赶在上一次确认的倒计时结束之前；否则拒绝启动。丢失是指请求出错、超时、非 2xx，或回执晚于 `delivery_budget_ms`：driver 记 runlog `deadman_renewal_lost` 后继续运行，下一次按间隔重试，不连发；同一时间只有一个续期在途。回执的倒计时或合约与请求不符仍然停机。报价只看最近一次确认的续期：距它的请求超过 `countdown_ms − delivery_budget_ms` 后不再发新挂单和改单（与没有续期时倒计时自然到期的处理相同），下一次确认后恢复。配了 `execution` 时还要求续期在 `command_costs.deadman` 计费的每个预算维度里最多占一半容量：每个窗口最多 `window_ms / renewal_interval_ms + 1` 次（示例 19 次/分钟）。Binance 按实际权重配置时，`x-mbx-used-weight-1m` 的 deadman 成本应为 10。 |
| `core.safety_policy.delivery_budget_ms` 怎么选 | — | 续期回执必须在请求后 `delivery_budget_ms` 内被内核确认，否则算丢失、不算武装。它要盖住一次网络往返（冷连接还包括 TCP 和 TLS 握手），再加调度余量：落盘续期记录、工作线程交回结果、主循环在两批入站记录之间轮询到它（`rest::DELIVERY_SCHEDULING_MARGIN_MS` = 100 ms）。取法：在部署主机上测到交易所的往返时延 RTT，取 `delivery_budget_ms ≥ RTT + 100`，建议 `2 × RTT + 100`（留抖动），再按 `3 × renewal_interval_ms + delivery_budget_ms ≤ countdown_ms` 定续期间隔。示例 500 / 3100 适用于 RTT 不超过 400 ms 的链路。Binance 启动时用测时钟偏移的那次 `GET /fapi/v1/time` 的往返时延核对：不满足 `RTT + 100` 就拒绝启动，报错给出建议值。Kraken 启动时不测往返时延（也不测时钟），预算太小时每次续期都记 `deadman_renewal_lost`、永远不武装、不报价（安全方向），需要按 runlog 自查。 |
| Kraken `cancelallordersafter` 回执 | — | 要求 `triggerTime − currentTime` 恰好等于请求的 `timeout`。文档（dead-mans-switch 页及 OpenAPI 的 `CancelAllOrdersAfterSuccessExample`）没有给出任何容差，唯一的示例恰好相差 timeout，所以不放宽。不相等时按“回执与请求不符”停机。 |
| `core.safety_policy.health_ttl_ms` | 示例 20000 | 只表示 feed 活性：连接在最近这段时间内证明过自己活着。它不代表行情新鲜。 |

### 风控和盈亏读的现金

账本按账务单位记现金（`cash_product_atoms`），比账务单位更细的手续费和现金记录各自舍入，精确差额另记（`fee_residual` / `cash_residuals`）。每次舍入最多半个单位，费率和下单规模固定时会总朝一个方向偏（例如 maker 返佣 −0.0000914 每笔都记成 −0.0001）。所以亏损上限（`mark_loss_limit`、准入时的财富检查）、已消耗亏损（`consumed_loss`）和状态里的 `marked_wealth` 一律用精确现金（记账值减累计差额）向下取整到一个账务单位：不高于精确值，且差不到一个单位，与成交笔数无关。状态里的 `equivalent_cash` 仍是记账值；对账一直按精确值比较。给模型的现金观测仍是记账值（WAL 里记录的模型观测要与之逐位一致），它不参与上面这些风控判定。内核 `State` 的结构没有变，但已有事件的应用结果变了，所以与下面两项一起把 `STATE_VERSION` 升到 8（见“检查点”一节）。

行情事件（`Ticker`、`PublicTrade`、`ReferencePrice`、`OfficialMark`）不再清空内核的账户健康；账户健康只按自己的截止时间过期，或被成交、现金、回执等账户事件清掉（盘口快照、盘口失效和深度不连续仍会清掉它）。依赖标记价的判断改用最新标记价：准入时的保证金和亏损检查按最新标记价计算，标记价相对账户健康那一刻的不利变动从权益和可用保证金里扣掉，持仓保证金因标记价上升而增加的部分也从可用保证金里扣掉，有利变动不计入；安全联锁看到的账户状态（deadman 续期依赖它）按同样方式重算，已消耗亏损随之只升不降，预算不够时锁存 `risk_budget_exceeded`。价格带检查本来就按官方标记价及其年龄判断，不变。

对账时，已准备但从未发送（没有任何发送尝试记录）的挂单不再要求交易所侧有记录，不报 `missing_known_order`；已有发送尝试的（含结果未知的）仍按可能存在处理。

## 限速冷却

收到限速响应后，冷却结束前不发任何请求，包括启动时的 `GET /fapi/v1/time`（配了 `execution` 时，冷却期内拒绝启动）。冷却记在 core WAL（内核事件 `RequestThrottled`），重启后仍然有效。

冷却只管 REST 请求和新建 WebSocket 连接。已建立的 WebSocket 连接上的消息（心跳 ping 等，成本 `ws_message`）照常准入、照常记账，不因冷却被拒，所以一次 REST 限流不会让公共流和私有流断开；冷却期内断开的连接要等冷却结束才重连（`ws_connect` 仍被拒）。依据：Binance USDⓈ-M 期货 General Info 的 LIMITS 一节（https://developers.binance.com/docs/derivatives/usds-margined-futures/general-info ，本次能读到的是 2026-11-12 从该站保存的副本，页面 canonical 为 legacy-docs 路径；当天再次抓取被站点的机器人校验挡住）写的是：限额按 IP 计、针对请求，收到 429 后须退避，继续请求会被自动封 IP（418，2 分钟到 3 天）；没有写封禁期内不得在已有 WebSocket 连接上发送。若以后文档写明封禁也覆盖已建立的连接，应改回一并拒绝。未经实网验证。

- 有 `Retry-After`：冷却到它给出的时间，不会更早结束。
- 429（以及 Kraken `apiLimitExceeded`、Binance -1003/-1015）没有 `Retry-After`：冷却到最长预算窗口结束再加 `margin_ms`。示例里最长窗口是 60000 ms，所以第一次是 65 秒。连续发生时每次翻倍，最长 `maximum_ms`。冷却结束后第一个成功响应把连续计数清零（内核事件 `RequestThrottleSettled`）。
- 418 没有 `Retry-After`：直接冷却 `maximum_ms`。
- `maximum_ms` 默认 3 天，取自 Binance USDⓈ-M 文档 general-info 页：IP 封禁时长对重复违规者从 2 分钟递增到 3 天。Kraken 的文档没有给出封禁时长，用同一个保守默认值。

### 人工清除冷却（`clear-request-cooldown`）

只在确认交易所限速已经解除后使用（例如冷却对应的封禁已到期，或交易所已确认解除）。封禁期间发请求会延长封禁。离线执行，不发任何请求：

```sh
BIN=target/release/exchange-connectors
# 1. 停服务（这个命令要拿 core WAL 的写锁，服务在跑时会失败）。
# 2. 从服务的拒绝信息里读出冷却结束时间：
#    "a rate-limit cooldown is recorded until server time <ms> ms; ..."
$BIN --venue binance --environment live --symbol BTCUSDC clear-request-cooldown \
  --config /var/lib/mm/binance-BTCUSDC/config.json \
  --blocked-until-ms <ms> --note "为什么确认已解除"
```

- `--blocked-until-ms` 必须等于 WAL 里记录的结束时间；没有冷却或数值不符时拒绝，什么也不改。
- `--note` 必填，1 到 1000 个可打印字符，原样写进 core WAL。
- 存在 `compliance_halt.json` 时拒绝（合规停机有自己的清除命令 `clear-compliance-halt`）。
- 成功时：core WAL 写入内核事件 `ClearRequestCooldown`（带 note），runlog 记 `request_cooldown_cleared`，告警 `cooldown_cleared`。连续计数一并清零。stdout 打印结果和这段操作说明。
- 打开 WAL 本身会写一条普通的 `Restart` 记录（和每次 `--resume` 一样），即使随后被拒绝。

注意：`RequestThrottled`、`RequestThrottleSettled`、`ClearRequestCooldown` 是新的 core WAL 事件，本版本之前的二进制不认识。

## 人工清除 `external_algo_order`（Binance）

锁存原因：私有流收到 `ALGO_UPDATE`、`STRATEGY_UPDATE`、`GRID_UPDATE` 或 `CONDITIONAL_ORDER_TRIGGER_REJECT`。本系统从不下条件单、策略单或网格单；收到这类事件说明专用账户里有本系统不控制的挂单。状态为 NEW 的条件单由 Algo Service 持有、还没进撮合引擎，恢复读的挂单列表看不到它，所以对账不能证明它已经消失，这个 halt 不会被对账清除（`margin_call` 同理）。锁存期间不新增风险，内核按退出计划撤掉本系统的挂单，deadman 照常。

运行中没有清除它的手段：生产控制口只接受 `status` 和 `trip`，halt 记在 core WAL 里，`--resume` 之后仍然锁存。清除用离线命令 `clear-operator-halt`（服务停止时执行），步骤：

1. 查明来源：在交易所自己的界面或官方接口里查看该账户、该合约的条件单/算法单（文档 “Current All Algo Open Orders (USER_DATA)”、“Query Algo Order”：`GET /fapi/v1/algoOrder`），以及策略交易和网格。找出并停掉下这些单的人或程序（这是专用账户，不应有）。
2. 撤掉它们：例如 “Cancel All Algo Open Orders (TRADE)”：`DELETE /fapi/v1/algoOpenOrders`（参数 `symbol`），用交易所界面或另一个已授权的工具，不经本服务。再确认该合约没有本系统以外的普通挂单。
3. 停服务：`touch <stop_file>` 或 `systemctl stop`（SIGTERM，同一条受控停机路径），等它退出，确认 evidence WAL 最后一条是 `Stopped`。
4. 离线清除：

```sh
BIN=target/release/exchange-connectors
$BIN --venue binance --environment live --symbol BTCUSDC clear-operator-halt \
  --config /var/lib/mm/binance-BTCUSDC/config.json \
  --halt external_algo_order --confirm-halt external_algo_order \
  --note "第 1、2 步查过什么、撤了什么"
```

5. 带 `--resume` 启动。首轮完整对账必须无 issue（runlog `recovery_completed`），之后才会报价。

`margin_call`（私有流收到 `MARGIN_CALL`）用同一个命令清除：`--halt margin_call --confirm-halt margin_call`。清除前先在交易所侧确认保证金率已回到委托允许的范围（必要时手工减仓或补保证金）。

命令的规则：

- 只接受 `external_algo_order` 和 `margin_call`；其它任何 halt 一律拒绝（内核事件本身也拒绝，不只是命令行检查）。要清的 halt 当前没有锁存时拒绝，什么也不改。
- `--confirm-halt` 必须和 `--halt` 完全相同，否则拒绝。
- `--note` 必填，1 到 1000 个可打印字符，原样写进 core WAL。
- 服务在跑时拒绝（要拿 core WAL 的写锁）；WAL 尾部不完整时拒绝（严格模式，不修复）；存在 `compliance_halt.json` 时拒绝。
- 成功时：core WAL 写入内核事件 `ClearOperatorHalt`（带 halt 名和 note），runlog 记 `operator_halt_cleared`；同时锁存 `reconciliation_required`，所以重启后在一次完整、无 issue 的对账之前不会新增风险。其它已锁存的 halt 不变。stdout 打印结果和操作说明。不发告警，不向交易所发任何请求。
- 打开 WAL 本身会写一条普通的 `Restart` 记录（和每次 `--resume` 一样），即使随后被拒绝。

注意：`ClearOperatorHalt` 是新的 core WAL 事件，本版本之前的二进制不认识。它不改变状态结构，也不改变已有事件的应用语义，所以 `STATE_VERSION` 不变（仍为 8）。

如果交易所侧已经无法核实（例如账户历史有缺口），仍可按旧办法从新的 WAL 重新起算：保留旧的 `core_wal` / `evidence_wal` 供审计，配置里换新路径；`core.initial_cash` 改为账户此刻的等价现金，`execution.recovery.inception_ms` / `retained_since_ms` 改为重新起算的时刻；不带 `--resume` 启动。

以上命令和流程只在进程内测试里验证过，未经实网验证。

## 停机后重启（`--resume`）

停机时内核锁存 `shutdown_requested`。重启时按 evidence WAL 的最后一条记录区分上次怎么结束：

- **上次干净停机**（最后一条是 `Stopped{clean:true}`）：
  - 纯公开模式（`private=false` 且没有 `execution`）：启动时立即清除该 halt（内核事件 `ClearCleanShutdown`，内核再核对一次无仓位、无未终结订单、无未决命令，否则拒绝），不告警。
  - 其它模式：启动时不告警该 halt，等第一次完整对账（无 issue）后与其它私有 halt 一起清除；对账不通过则保持锁存。
  - runlog 记 `resume_after_clean_stop`（`cleared` = 1/0）。
- **其它情况**（没有停机记录：崩溃、`kill -9`、出错退出；或 `Stopped{clean:false}`：到期仍未平）：halt 保持锁存，照常告警，另发一条 `unclean_restart` 告警，runlog 记 `resume_after_unclean_stop`。

注意：`ClearCleanShutdown` 是新的 core WAL 事件，本版本之前的二进制不认识它。回退到旧二进制时，只有在含该事件的记录已被检查点覆盖的情况下才能 resume。

## 升级与离线 WAL 工具

检查点保存的是内核 `State` 的完整序列化，头部记录状态结构版本（`engine::STATE_VERSION`，当前为 13）。版本 1 的检查点头部不写这个字段，所以比它更早的二进制也能读版本 1 的检查点。版本 2 起 `qvi::Decision` 多了 `advantage` 和 `epsilon_a` 两个字段，版本 3 起请求预算多了 `throttle` 和 `throttle_streak`，版本 4 起内核配置多了 `price_band_gate`、合约多了可选的 `price_band`，版本 5 起账本里的成交可以带 `fee_residual`（交易所报的费用比账务单位更细时，舍入到账务单位后的精确差额）。版本 6 起安全状态多了 `confirmed`（最近一次确认的 deadman 续期）、安全策略多了可选的 `renewal_interval_ms`。版本 7 起账本可以带 `cash_residuals`（资金费、返佣、划转等现金记录比账务单位更细时的同类精确差额）。版本 8 的结构与版本 7 相同，变的是三项应用语义：风控（亏损上限、已消耗亏损、准入财富检查）改读精确现金；行情事件不再清空账户健康，官方标记价改为按最新标记价重算保证金、亏损和安全联锁；对账不再把从未发送的已准备挂单报为缺失。版本 9 起模型的误差预算多了 `event_tail` 一项，而且每一项都带来源（`ErrorTerm`：金额加上它的计算方法或声明证据），不再是裸数字；模型制品多了 `baseline_action`（决策门配对比较的基准动作）；内核状态多了 `continuous_batch_time`（定时批次律按“上一个带标签批次的接收时刻”计批次，不再按任意上一条证据或决策时刻，接收抖动按发布包声明的 `receipt_jitter_seconds` 容忍）；模型制品的参数化执行模板可以带 mode 目录 `catalog`；干预之后的模型证据只能按基准 flow 条件化；内核状态多了 `continuous_likelihood`（最近一批证据的对数似然、批数和累计和），core WAL 里每条 `ContinuousEvidence` 记录带审计用的 `log_likelihood`。版本 10 起连续制品可带 `receding_horizon_clock`（固定价值时刻决策、回映到内核时钟）、`qvi_runtime::Feature::QuoteEdge`、执行目录标注每个未决命令的边与 `post-waiting` 侧态（目录模式签名随之改变）。版本 10（同批次）`qvi::ErrorBudget` 多 `online_step` 项（来源 `OnlineStepHalving`），连续制品可带 `restricted_value`（无新风险价值，决策门比较的基准），`qvi::Decision::advantage`/`epsilon_a` 对其取值。版本 11 起连续制品可带 `gated_value`（门限价值 Û 与其求解时的门界 `qvi::Gated`），在线决策按此给每个候选排序；无它则不准入新风险。版本 12 起门限价值 Û 用被侵蚀准入求解（风险动作仅在与其共享单元格的每个节点均准入、相邻切片时刻也均准入时计数），且在包含发布价值每个切片时刻的时间网格上，在线门也要求每个插值支撑节点均准入；版本 11 的 Û 会在在线门现拒绝的准入上计数。同版本（同分支）内：门限价值自带误差预算；`belief_qvi::Model` 可带 `truncated_axes`（由绑定特征类型推导）与 `TruncationExtension` 误差来源的 `exit` 界；求解更早的价值将截断后的移动作出口处理而非作出口估值。第五轮求解复核（同分支，仍为 12）：侵蚀进一步要求单元格中心处的每个节点亦准入（`qvi::Gated`），因此更早求解的 Û 会在单元格内被在线保证金测试拒绝的准入上计数。版本 1 到 7 的检查点对本版本是“不兼容”。版本 8、9 的检查点在不涉及其新增字段的回放下可读，但任何版本 8、9 的检查点经版本 12 重放若触及新增语义（精确现金风控、账户健康重算、对账缺失变更、误差预算来源、基准动作配对、批次计时、目录模式签名、在线步长、受限价值、门限价值、侵蚀准入、截断轴、出口界），其结果与原版本重放不同，故亦判为“不兼容”。

- `--resume` 沿用 WAL 里记录的内核配置。版本 4 之前建的 Binance WAL，合约里没有 `price_band`，而 exchangeInfo 列有 `PERCENT_PRICE`，所以恢复时的合约比对会拒绝启动 execution；要用价格保护，需要按新配置从新 WAL 开始。这项比对在对账恢复里进行，没有账户访问的运行不做。

- 新二进制的 `STATE_VERSION` 与检查点不同时，该检查点被判为“不兼容”：不读取、不隔离（回退到旧二进制时仍可用），runlog 记 `checkpoint_rejected`。
- 所有检查点都不可用时只能全量重放，这需要从 `seg000001` 起的每个段都在原位。缺段时拒绝启动，错误信息列出需要的段、`archive/` 里有哪些、哪些只有压缩/改名形式、哪些已经不存在。
- 因此升级（`STATE_VERSION` 变化）前：
  1. 用旧二进制停服务（干净停机）；
  2. 确认 `archive/` 里从 `seg000001` 起的段齐全（`archive_retention` 删过的段无法恢复：那样只能继续用旧二进制，或接受从新 WAL 开始）；
  3. 把这些段移回 WAL 旁边（压缩过的先解压成原名）；
  4. 用新二进制离线补写检查点（一次全量重放），再校验：

```sh
BIN=target/release/exchange-connectors
$BIN --venue kraken --environment live --symbol PF_XBTUSD wal-checkpoint --wal /tmp/kraken-shadow/core.wal
$BIN --venue kraken --environment live --symbol PF_XBTUSD wal-verify --wal /tmp/kraken-shadow/core.wal
```

  5. `serve --resume` 启动；之后新检查点写成新版本，已覆盖的段照常归档。
- `wal-verify`：只读。逐个检查点校验并重放到链头，报告 `verified` / `incompatible` / `invalid` / `not_in_chain`、缺段、隔离文件和遗留临时文件；`--full-replay` 再从第 1 条全量重放，逐个比较检查点所在序号和链头的状态摘要（需要所有段在原位，长 WAL 很慢）。无法恢复或摘要不一致时退出码非零。
- `wal-bench`：离线测一块盘的 WAL 写入能力（服务自己的写入路径和组提交参数），见 `deploy/README.md` 第 3 节。
- `evidence-report`：离线、只读的 evidence WAL 数据质量报告（哈希链含 `archive/`、计数、断连原因、盘口序号缺口、静默与速率、交易所时间差），见 `deploy/README.md` 第 13 节。
- `wal-checkpoint`：在 `--through`（默认最后一条记录）处写检查点，从不晚于它的最新可用检查点重放，没有就从第 1 条重放。不修改 WAL；服务运行中也可以执行（临时文件加锁，服务不会删它）。命令行的 `--symbol` 必须与 WAL 一致。

## 配了 execution 才有的约束

上面四个服务和影子示例都没有 `execution`。带 `execution` 的示例有两个：`kraken-demo-execution.json` 和 `binance-demo-execution.json`。两者都是 demo 环境、合成规则、`emergency_only=true`（只做保护：撤单、减仓、deadman、对账，从不报价），都会读凭据。两者都能通过下面全部校验，包括按交易所文档权重的请求负载核算（有测试固定），**未经实网验证**；`binance-demo-execution.json` 的请求预算用交易所的真实维度名（`x-mbx-used-weight-1m` 2400/分钟、`x-mbx-order-count-10s` 300、`x-mbx-order-count-1m` 1200，另加 `ws-messages-1s` 10/秒，依据文档“WebSocket connections have a limit of 10 incoming messages per second”），统一的 `query` 成本记为 4（本地预算只能按种类计费，见下文“恢复的请求负载”），depth 快照（`public_read`，`limit=1000`，文档权重 20）记 20，listenKey 记 1，deadman 记 10。里面的 `inception_ms` / `retained_since_ms` 是占位值，要改成账户开始由本系统管理的时刻（离启动越近，首轮恢复读的历史越少，越不容易超过 `maximum_cycle_ms`）；`account` 预算容量 2400/分钟也是合成值，要换成交易所实际限额。

配了 `execution` 时，启动前必须满足：

- `private=true`。
- 除非 `emergency_only`，必须有 `model_release`，而且 `model_release.maximum_market_age_ns` 不超过 3 秒。
- `execution.recovery.health_ttl_ms` 不超过 5000 ms。
- `execution.clock_check_interval_ms`（默认 300000）大于 0。
- 时序互相一致（`daemon::validate_execution_timing`，报错时写明是哪几个值冲突）：
  - `execution.maximum_admission_ms` 不小于 `timeout_ms`（请求在准入上限内一定结束），`execution.lease_ms` 大于 3 × `maximum_admission_ms`；
  - `maximum_admission_ms` 和 `ping_interval_ms` 都小于 `execution.recovery.health_ttl_ms`；
  - `refresh_ms + maximum_cycle_ms + ping_interval_ms + 2 × maximum_admission_ms < health_ttl_ms`。原因：deadman 续期只有在“现在准入、最晚 `maximum_admission_ms` 后结束”仍早于所有健康截止时间时才发送。账户健康从一次恢复提交起持续 `health_ttl_ms`；它带的传输健康从提交前最后一次心跳算起，安静连接上最多早一个 `ping_interval_ms`；下一次提交最晚在 `refresh_ms` 之后，再加一个在途写入推迟的开始（`maximum_admission_ms`），再加整轮恢复（`maximum_cycle_ms`）。示例：400 + 2000 + 500 + 2 × 1000 = 4900 < 5000。
  - `maximum_cycle_ms` 大于 `ping_interval_ms`：恢复提交前要等账户读完之后私有流的下一个帧（见下文“恢复的覆盖水位线”），安静连接上最多等一个 ping 间隔。
  - 恢复的读取和 deadman 续期合计，在 `command_costs` 计费的每个预算维度里最多占四分之三容量，其余留给下单和撤单。没有 `recovery.light` 时：每 `refresh_ms` 最多一轮完整恢复，每轮至少 `auto_recovery::minimum_queries_per_cycle` 个查询（Kraken 10 个，Binance 12 个，绑定费率表时 13 个）。有 `recovery.light` 时：每 `refresh_ms` 最多一次轻量刷新（4 个查询），每 `full_spacing_ms` 最多一轮完整恢复（Kraken 10 个、Binance 12 个查询），每 `commission_refresh_ms` 最多一次费率读取。超出时恢复会等预算、超过 `maximum_cycle_ms`，这一轮作废重来，账户一直锁着，所以启动前就拒绝。
  - 同样的负载按交易所文档里每个端点的权重核算，在交易所每个限速池里最多占四分之三（`request_load::check`，报错时列出每一项的次数和权重）。见下一节。
- 运行中如果续期仍然赶上健康快到期（例如心跳比 `ping_interval_ms` 晚到），driver 跳过这一轮续期并立即开始一轮恢复来刷新健康（每次健康观测最多一次），runlog 记 `deadman_renewal_lost`（detail 写明“renewal skipped”），不再停机。少续一次是安全方向：交易所的倒计时更早到期，距上次确认超过 `countdown_ms − delivery_budget_ms` 后也不再发新挂单。

否则拒绝启动。

### 恢复的请求负载：轻量刷新与完整对账（`recovery.light`）

以前每个 `refresh_ms` 都做一整轮恢复来续账户健康，按交易所文档的端点权重核算撑不住（下表数字取自官方文档，2026-11-12 读取，未经实网验证）：

| 端点（Binance USDⓈ-M，权重池 REQUEST_WEIGHT 2400/分钟） | 权重 | 轻量 | 完整 |
|---|---|---|---|
| `GET /fapi/v1/exchangeInfo` | 1 | | 1 次 |
| `GET /fapi/v1/accountConfig` | 5 | | 1 次 |
| `GET /fapi/v1/symbolConfig` | 5 | | 1 次 |
| `GET /fapi/v1/commissionRate` | 20 | | 每 `commission_refresh_ms` 最多 1 次 |
| `GET /fapi/v3/account` | 5 | 1 次 | 2 次（前后各一） |
| `GET /fapi/v3/positionRisk` | 5 | 1 次 | 2 次 |
| `GET /fapi/v1/openOrders`（带 symbol） | 1 | 1 次 | 1 次 |
| `GET /fapi/v1/allOrders` | 5 | | 至少 1 页 |
| `GET /fapi/v1/userTrades` | 5 | | 至少 1 页 |
| `GET /fapi/v1/income` | 30 | | 至少 1 页 |
| `GET /fapi/v1/premiumIndex`（带 symbol） | 1 | 1 次 | 1 次 |
| `POST /fapi/v1/countdownCancelAll`（deadman） | 10 | | |
| 合计 | | 12 | 73（另加费率 20） |

来源：`https://developers.binance.com/legacy-docs/derivatives/usds-margined-futures/` 下的 `market-data/rest-api/Exchange-Information`（`rateLimits`）、`account/rest-api/Account-Config`、`account/rest-api/Symbol-Config`、`account/rest-api/User-Commission-Rate`、`account/rest-api/Account-Information-V3`、`trade/rest-api/Position-Information-V3`、`trade/rest-api/Current-All-Open-Orders`、`trade/rest-api/All-Orders`、`trade/rest-api/Account-Trade-List`、`account/rest-api/Get-Income-History`、`market-data/rest-api/Mark-Price`、`trade/rest-api/Auto-Cancel-All-Open-Orders`。

Kraken（`https://docs.kraken.com/exchange/guides/futures/ratelimits.md`）：`/derivatives` 池 500/10 秒，`accounts`、`openpositions`、`openorders` 各 2，`cancelallordersafter` 25，公开端点（`instruments`、`tickers`）不计；`/history` 池最多 100 个令牌、每 10 分钟补 100，`historicalorders` 1、`historicalexecutions` 1、`accountlog`（count 51–1000）3。这里把 `/history` 池按“任意 10 分钟内最多 100”核算，比令牌桶更严。轻量刷新 6（`/derivatives`），完整恢复 10（`/derivatives`）+ 5（`/history`）。

旧配置的核算（每窗口次数 = 窗口 / 周期 + 1）：Binance 每 400 ms 一轮完整恢复（含费率）是 151 × 93 + 20 × 10 = 14243，每 1000 ms 一轮是 61 × 93 + 200 = 5873，都远超 1800（2400 的四分之三）；健康期限不超过 5000 ms 的时序规则下 `refresh_ms` 最大约 1100 ms，所以没有可行的旧配置。Kraken 每 400 ms 一轮：`/derivatives` 26 × 10 + 4 × 25 = 360，可以；`/history` 1501 × 5 = 7505，对 75 的上限超出 100 倍。

现在的做法（配 `execution.recovery.light`）：

- **轻量刷新**，每 `refresh_ms` 一次：只读决定“当前状态”的端点（账户、持仓、活动挂单、标记价），与内核比对（仓位、等价现金、每张挂单），并要求私有流在读取期间没有任何账户/订单/成交事件、读取之后又来过至少一帧。一致时只续账户健康，不写对账记录、不推进水位线。
- **完整对账**（历史成交、订单历史、收入/资金流水、账户模式、规则、标记价，按 `commission_refresh_ms` 读费率），在以下情况触发：距上次干净的完整对账满 `full_refresh_ms`；锁存了任何一个完整对账才能清除的 halt（`reconciliation_required`、`account_refresh_required`、私有流断开/缺口/未锚定/缺快照、账户模式未证实、`recovery_not_converging` 等）；轻量刷新发现差异或读取失败；运行开始和停机时。两轮完整对账的开始至少相隔 `full_spacing_ms`（停机时那一轮除外），失败后还按原来的退避推迟。
- 不变量：
  - 轻量刷新发现任何差异（仓位、等价现金、挂单、不是本系统下的挂单、未决命令），或读取期间私有流出现账户事件，立即锁存 `account_refresh_required`：内核停止新增、健康作废，下一轮必须是完整对账。
  - 私有流有缺口时不靠轻量刷新续命：每种缺口都锁存一个只有完整对账能清除的 halt，锁存期间轻量刷新在读取之前就拒绝。
  - 完整对账过期：轻量刷新给的健康最晚到上一次干净完整对账之后 `full_valid_ms`；距那次对账满 `full_refresh_ms` 后不再做轻量刷新；完整对账一直做不成时健康就此过期，不再报价，deadman 不再续期。
- runlog：轻量刷新沿用 `recovery_started` / `recovery_completed` / `recovery_account_changed`（升级，detail 写原因）/ `recovery_abandoned`，`values.light` = 1。
- 配置校验（`auto_recovery::LightPolicy`）：`refresh_ms` 和 `maximum_cycle_ms` < `full_spacing_ms` ≤ `full_refresh_ms`；`full_refresh_ms + health_ttl_ms` ≤ `full_valid_ms` ≤ 900000；`full_spacing_ms` ≤ `commission_refresh_ms` ≤ 86400000。负载按上表核算，任何池超过四分之三就拒绝启动并列出数字。

示例的核算：`binance-demo-execution.json`（`refresh_ms` 1000，`full_spacing_ms` 10000，费率每 600000 ms，续期每 3100 ms）为 61 × 12 + 7 × 73 + 1 × 20 + 20 × 10 = 1463 ≤ 1800；`kraken-demo-execution.json`（`refresh_ms` 400，`full_spacing_ms` 45000）为 `/derivatives` 26 × 6 + 1 × 10 + 4 × 25 = 266 ≤ 375，`/history` 14 × 5 = 70 ≤ 75。Kraken 的 `/history` 池决定了完整对账至少相隔约 43 秒。

限制（如实说明）：

- 每轮只按最少的读取核算：每类历史 1 页、没有逐单查询。更多的页和逐单查询（Binance `GET /fapi/v1/order` 权重 1）占用剩下的四分之一；不够时这一轮等预算，可能超时作废，账户保持锁定。
- 本地请求预算（`core.requests`）只能按请求种类计费，所有读取都记同一个 `query` 成本；Binance 每个响应带 `X-MBX-USED-WEIGHT-1M`，内核会把它并入本地预算，Kraken 没有这个头，本地计数只能近似。交易所的真实上限由上面的文档核算保证。
- Binance 的 `ORDER_TRADE_UPDATE`、`ACCOUNT_UPDATE` 以及 Kraken 的 `open_orders`、`balances`、`open_positions` 推送都会锁存 `account_refresh_required`，所以每次下单、成交之后都要等一轮完整对账（最多 `full_spacing_ms`）才会再报价；如果交易所频繁推送 `balances`/`open_positions`，轻量刷新几乎用不上。是否允许轻量刷新吸收内核自己能解释的订单事件，需要统筹另行设计。
- 以上全部只在回环和替身测试里验证过，未经实网验证。

### 交易所侧终止的订单与恢复退避

- 交易所自己结束的订单（deadman 倒计时撤单、强平、管理员撤单、到期）：恢复读到它在订单历史（Binance 另有逐单查询）里的终态记录，且方向、总量、已成交量与内核一致、内核没有在途命令时，写内核事件 `OrderClosed`，订单收敛为终态，对账不再报 `order_difference`。成交量不一致时先补成交，订单保持原状由对账报告。订单仅仅不在活动挂单列表里，不算终态证据。
- Kraken `open_orders` 的移除消息（只有 `order_id`、`is_cancel`、`reason`，如 `dead_man_switch`）解码为移除事实，锁存 `account_refresh_required`，促使恢复去读该订单的终态。
- 恢复以 `AccountChanged` 结束时不再立即重跑：下一轮推迟 `refresh_ms`，之后每次连续失败翻倍，最长 60000 ms；成功一次就复位。连续 8 轮（约 255 个 `refresh_ms`）都没对上，锁存 halt `recovery_not_converging`：不再新增风险，内核的退出计划撤掉挂单；恢复仍按上限间隔重试，第一次完整、无 issue 的对账自动清除它。
- 一轮恢复的某次读取失败（非 2xx、响应体不完整、传输失败、读取线程丢失）或整轮超过 `maximum_cycle_ms` 时，这一轮作废：它还没有提交任何东西，账户保持原来的锁定状态；仍在途的读取被放弃（其尝试记为未解决）。runlog 记 `recovery_abandoned`，detail 写原因；下一轮按与 `AccountChanged` 相同的退避推迟，连续次数也计入同一个 `recovery_not_converging` 上限。之前这类失败会让 driver 致命停机且不先撤单。失去授权、合规停机、与内核矛盾的证据仍然停机。
- 注意：`OrderClosed` 是新的 core WAL 事件，本版本之前的二进制不认识它（内核 `State` 的结构没有变，`STATE_VERSION` 不变）。

### 恢复的覆盖水位线和完整性

- 水位线在读账户之前记录（各私有源的内核帧计数），`private/transport` 取最后一次账户读取结束时的计数加 1：提交前私有流必须在 REST 快照之后至少再来一帧（心跳或数据），证明它在快照之后仍然活着、覆盖了快照。没来就等（在 `maximum_cycle_ms` 之内），内核对账时再核对一次，不满足报 `private_overlap:<源>`。
- `fills_complete`、`cash_complete`、`orders_complete` 按历史分页是否读到末尾如实填写：某类历史读满 `maximum_pages` 页还没读完，该类标为不完整，内核报 `*_not_complete`，这一轮不对上（按上文退避重试）。以前这种情况是 driver 致命停机。

### 运行中复测交易所时钟（Binance）

driver 启动时测一次服务器时钟偏移（`GET /fapi/v1/time`），偏移超出 `execution.server_uncertainty_ms`，或签名请求会落到 `recvWindow`（5000 ms）之外时拒绝启动。运行中每隔 `execution.clock_check_interval_ms` 再测一次：

- 请求经请求预算准入（`public_read` 成本），和其它服务读取一样记账；限速冷却期内不测。测量在单独线程上执行，不阻塞主循环。
- 偏移超出上述范围：内核锁存 halt `server_clock_offset`（`Trip`）。不再新增风险，已挂的单按紧急计划撤掉，发 `halt` 告警，runlog 记 `server_clock_out_of_bounds`。
- 连续 3 次测量失败（传输错误、非 200、预算不准入）也按偏移未经核实处理，同样锁存。单次失败只记 runlog `server_clock_check_failed`。
- 恢复：锁存后，本次运行内不会解除，之后测量正常也不解除。重启后 driver 启动时重新测量（不合格就拒绝启动），通过后，该次运行的第一次完整对账清除这个 halt。
- Kraken 不做这项复测（启动时也不测）。

私有流过载，或者公开流连续过载导致停机时，先按内核的紧急计划尽力撤单，再停机。撤单走 driver 已有的路径：发送前落盘、请求预算、fencing，总时长不超过一个 `timeout_ms`。没撤完的，交给交易所的 deadman。

## 模型发布包的误差预算、决策门与支持域（`release-build-kraken.json`）

`release-build-kraken.json` 只是格式示例：合成模型（2 个隐状态、无特征），里面声明的误差数值和证据哈希（哈希是描述文字本身的 sha256）都不是证据，不能据此交易。下面这些规则全部只在合成数据和回环测试上验证过，**未经实网验证**。

- **误差预算**：`build-release` 的输入必须带 `errors`。发布包里的八项误差都有金额和来源，任一项缺失都拒绝构建：
  - `interpolation`：把每条轴在格点中点加密一次，用同一模型重解，取所有发布时刻、加密格点上的最大差值，乘 Richardson 系数 `1/(1−2^−0.5)` ≈ 3.41（假定单调格式最差的 1/2 阶收敛）。
  - `time_discretization`：时间步和 CFL 数同时减半重解，同样的系数。
  - `state_truncation`：把非单纯形、非风险预算的轴两端各外扩四分之一格数重解，差值乘 2（假定再外扩的影响逐次减半）。没有可截断的轴时为 0，来源里写明。
  - `statistical`、`structural`、`action_restriction`、`belief_compression`、`event_tail`：求解器算不出，由发布包声明正数上界、证据 sha256 和说明。声明为 0 视为“把未知写成 0”，拒绝。`calibrate-release` 会报告留出数据的对数似然，但还不会把它换算成金额，`statistical` 仍只能声明。
  - `errors.maximum_nodes` 限制这几次对照求解的格点数；超出就拒绝构建，不降级。
  - 2026-11-13 起（发布包格式 2）：五项里任一项可以写 `{"unknown": "<原因>"}`，包照样构建，但门因此不新增风险；`statistical` 可以写 `{"perturbation": …}`（按拟合标准误移动参数重解），后退时域的包 `event_tail` 可以写 `{"computed": "horizon_doubling"}`。包里带着 program 和误差输入，`validate` 检查每一项的来源与输入一致（数值项只能是本网格、本时间步的重解来源），`verify-release` 默认完整重建并比对 artifact 哈希（`--structural-only` 只做前者）。
  - 这些是经验估计，不是全域误差证明。在线决策时的局部步长（`0.9/rate` 与复核上限）与离线步长不同，这部分误差只由时间步减半近似覆盖。
- **决策门**：发布包声明 `baseline_action`（每个 mode 里都存在、不带命令的 flow，示例为 `keep`）。会挂单或改单的候选，只有在 `Q(候选) − Q(基准) − 2×误差预算总和 > 0` 时才可选；误差任一项未知就一律退回基准。平局选基准。定时批次周期大于 `maximum_review_seconds` 的包在构建期拒绝，使线上候选集与离线求解一致。注意：等待保留了稍后再挂单的选择权，所以“现在挂单”的优势远小于单笔奖励。
- **定时批次时钟**：`ScheduledLaw.receipt_jitter_seconds` 必填（小于周期的一半）。每个带标签的批次算一步，与上一个带标签批次的接收间隔须在 `interval ± receipt_jitter_seconds` 内；不带标签的旁证据不推进批次律。晚到或漏批仍然拒绝（进入 ModelUnavailable/ModelFault，不新增风险）。
- **特征观测规则**：发布包里凡是服务会观测的特征，都必须在 `binding.observation` 显式写 `Conditioned` 或 `Predicted { tolerance }`，不再隐含“零容差精确预测”。
- **费用**：`joint_wealth` 里每条成交腿须写 `liquidity`（`Maker`/`Taker`），费率按合约 `fee_schedule` 推导；写了不同的 `fee_rate`、没有角色、固定费用为负或合约没有费率表，都拒绝构建。
- **支持域**：所有上界不超过 2^53（拒绝 `i64::MAX` 这类占位值）；单笔数量不超过合约 `max_quantity`；官方标记价在合约价格规则内；参考价、标记价、库存的支持范围必须落在价值函数对应轴内。构建时和服务加载发布包时都检查。支持域仍由构建者声明：导出工具已经有了（见下一节），但还不会从数据分位数生成支持域。
- **执行 mode 目录（成交之后继续工作）**：模型的离散 mode 只看当前活跃订单（按方向和名次：总量、已成交、在途命令）、未决命令（种类和状态）和库存；订单号、代次、绝对价格和已终结的订单都不进入 mode，价格用 `BestBid`/`BestAsk`/`SlotPrice` 的 tick 偏移。会发命令的发布包必须在 `execution.catalog` 声明目录（`sides`、`order_lots`、库存手数范围），否则构建拒绝。目录生成器列出全部（库存 × 每侧状态）组合，每侧状态是：空；订单已全部成交、但它的挂单或撤单命令还没有回执；每种总量的订单在“已准备未发出”“已发出”“挂着”“撤单已准备/已发出”下、每个已成交量 `0 ≤ f < 总量`。构建时检查：`binding.mode_signatures` 正好是目录且顺序一致；每个干预都有模板，并复位到其命令准备后的 mode；挂单只能在该侧为空的 mode，且全部成交后库存仍在范围内；不带分隔符的观测标签不得改变 mode，`"<基础标签>=><目的 mode 名>"` 形式的标签必须复位到它点名的 mode。会话按“这批证据有没有改变执行状态”自动选标签（不是收到批次引起的变化，例如未发出的命令过期，用空的基础标签）；干预之后按基准 flow 观测（以前会退回 `initial_flow`）；决策所在的执行 mode 一旦改变（确认、成交、撤单），立即重新决策，不等复核时刻。
  - 首版限制（设计选择，不是交易所的性质）：每侧最多一张单；只支持挂单和撤单模板（不支持改单、减仓）；库存放在 mode 里（`Inventory` 不能同时是特征）；在途命令只列 `Prepared`/`Attempted`。超时（`Unknown`）不在目录里：内核本来就会为它停下对账，模型报不支持、不新增风险。执行状态的变化只在非定时 flow 上可观测。目录里的转移由发布包的观测律决定；律里没有的转移一旦发生，模型报不支持、不新增风险。
  - 仓库里没有由真实数据产出的目录发布包。测试用的是合成模型（`crates/mm-core/tests/support`），速率和奖励都是编的，只说明成交之后模型还能按规矩继续决策，不说明能赚钱，**未经实网验证**。
- **逐批对数似然**：每条模型证据的对数似然写进 core WAL 的 `ContinuousEvidence.log_likelihood`（只作审计，重放时重新计算、不读取它），内核状态 `continuous_likelihood` 保留最近一批、批数和累计和。可以直接读 WAL 离线画逐批对数似然，不必重放模型。目前没有决策读取它，也还没有失配报警阈值。
- **结算现金容差**：`execution_lift::Lift` 必须声明 `cash_tolerance`（有限、非负、小于一个 tick 一手价值的一半）。自融资账与目的状态现金的比较改为在这个容差内相等，不再用浮点精确相等；差一个 tick 的成交不会被吸收。

## 从录制数据到发布包：导出、拟合、评分、构建

四步全部离线，不连接交易所、不读凭据。下面的结论只来自本机一次 3 分钟的公开 L2 试跑录制，**未经实网验证**，也不说明任何报价能赚钱。

### 1. 导出训练序列（`export-training`）

```sh
B="target/release/exchange-connectors --venue kraken --environment live --symbol PF_XBTUSD --maximum-bytes 268435456"
gzip -dc ~/Projects/kraken-census/l2/trial/kf/kf-20261113-00-r1794530127.ndjson.gz \
  | $B export-training --service examples/kraken-shadow.json --spec spec.json \
      --l2 - --output dataset.json --scratch /tmp/export-scratch [--maximum-records 100000]
# 或者：--evidence-wal <服务的 evidence WAL>（只接受纯公开运行）
```

- 录制按原样交给线上同一个 `Session` 和内核（同一个适配器、盘口、健康推导），会话上挂一个只读的观测记录器；每批之后按会话模型接入的同一顺序检查：行情输入齐全且盘口健康、支持域、`delivered` 投影、时间严格递增、签名在 `batch_labels` 里。通过的批次成为一条记录，带接收时的特征值（与线上条件化用的是同一个函数）；第一条是先验。线上会拒绝的批次结束当前序列（与有恢复合同时相同：下一个好批次重新给先验），原因计入 `breaks`。
- `spec.json`（`training_export::Spec`）就是发布包的观测部分：`features`、每个特征的 `observation` 规则、`initial`、`initial_flow`、`support`、`maximum_market_age_ns`、`schema`（量化规则，见下）和 `batch_labels`。不写 `batch_labels` 是“发现模式”：每个签名就是自己的标签，只用来看实际出现哪些签名。
- 输出带输入文件的 sha256，命令行打印数据集文件的 sha256、各签名的条数和中断原因。
- 不能复现、已写明的差别：模型时钟用接收时刻（服务用的是 apply 时刻，多了排队时间）；公开录制没有决策，所有记录都按 `initial_flow` 观测；定时器心跳不导出；模型自身似然的错误要到评分时才看得到。带私有记录的 evidence WAL 拒绝导出。
- 回放对照测试（`crates/exchange-connectors/tests/training_export.rs`）：同一段录制，导出的标签、时钟、特征值与配了发布包的线上会话逐条相同，导出序列的逐批对数似然与线上内核逐批相同。

**批次内容量化（`observation_schema`）**：发布包可以声明量化规则，签名在原来的事实类型后面加上：主动方向的成交（`tb`/`ts`：相对批次前买一卖一 `in`/`at`/`thru`，无盘口 `nb`，加成交手数分箱）、自己的成交手数分箱（`fb`/`fs`）、买一卖一数量不平衡分箱（`imb`）、自己每侧最优挂单离最优价的 tick 数和前方量上界（`qb`/`qa`；看不到在价位内的名次，整档减去自己的量都算在前面，偏保守）、外部参考价相对本所中间价的偏离（`xdev`；目前没有外部源，声明了就一律是 `xdev=na`，不写成 0）。不声明时签名与以前一样。同类型、不同成交量的两批从此可以落到不同标签、得到不同后验（`tests/observation_content.rs`）。实际数据里，Kraken 的盘口增量通常比对应的成交先到，所以很多主动卖单相对“批次前”盘口显示为 `in`（价位已被删掉），这是消息顺序造成的，不是成交在价差内。

### 2. 拟合与校准（`calibrate-release`）

```sh
$B calibrate-release --plan plan.json --dataset dataset.json --output build.json --report report.json
```

`plan.json`（`release_calibration::Plan`）= 发布模板（程序结构、支持域、标签、误差输入、恢复合同，也就是部署参数）加上要拟合什么。数据集必须是在模板自己的观测合同下导出的，不一致就拒绝。各项拟合（`mm_core::joint::fitting`，也都是 `model` 命令的 job：`fit_diffusion`、`fit_hawkes`、`fit_latency`、`fit_program`）都按时间切分，前段拟合、后段报告样本外对数似然和校准量：

- 漂移/方差：布朗增量的极大似然；报告留出段 1/2 个标准差内的比例和增量为 0 的比例。
- Hawkes：共享一个衰减率、每通道常数基线、非负激发、每通道拟合标记尺度；标记用事件的实际手数；报告留出段对数似然、同数据的泊松对照、时间重标定统计。程序里每个成交标签的激发量取该标签记录的实际平均手数，不再是编译期常数。
- 延迟风险率：给了样本才拟合；没有样本时原样返回先验，`status = "no_data"`，报告的 `no_data` 列表里写明“无数据、取保守先验”。
- 观测模型速率：在编译程序的层面拟合，每个候选都重新挂上记忆和联合财富；报告训练/留出对数似然、模板参数下的留出对数似然、留出段每个标签的观测次数与模型期望次数。
- `prior_evidence_hash` 设为数据集文件的 sha256；`calibration_version` 由流程生成：`fit-v3:dataset=<前16位>:plan=<前16位>:report=<前16位>`（v2 起 Hawkes 衰减率上限为 1/max(时间戳分辨率, 执行延迟)、同刻记录在格内插补；v3 起时间戳分辨率识别非十进网格，如 4ms）。

### 3. 评分与构建

```sh
$B model --input score-job.json --output score.json     # {"score_observed": {...}}
$B build-release --input build.json --output release.json
$B verify-release --input release.json
```

### 本机试跑（2026-11-12，trial 录制 r1794530127，PF_XBTUSD，release 构建）

| 步骤 | 命令 | 耗时 | 结果 |
|---|---|---|---|
| 发现导出（全文件 511,119 条） | `export-training`，无 `batch_labels` | 31 s | 510,661 条记录，53 种签名：book_delta 508,633，trade 1,631，mark+reference 397 |
| 导出（前 100,000 条，约 35 秒行情） | `export-training`，140 个签名 → 13 个标签 | 6 s | 99,815 条记录，1 个序列，数据集 28 MB |
| 拟合 | `calibrate-release`（观测模型 8 个参数、4 轮；Hawkes 300 轮） | 388 s | 见下 |
| 评分 | `model` + `score_observed` | 7 s | 全序列对数似然 = 训练段 + 留出段，与报告一致 |
| 构建 / 校验 | `build-release` / `verify-release` | < 1 s | 通过 |

拟合结果（只说明工具跑通，不是研究结论）：

- 标记价漂移/方差：留出增量 99.98% 为 0（标记价约每秒才变一次），1 和 2 个标准差内的比例都是 99.98%（应为 68% / 95%）：布朗模型不适合这个特征，报告如实显示了失配。
- Hawkes（训练 392 笔成交，留出 168 笔）：留出对数似然 −562.6，泊松对照 −981.6；时间重标定均值 0.77（应为 1），KS 0.15，仍然失配。衰减率约 3,950/s、标记尺度收敛到约 1e-12：同一毫秒成批到达的成交让衰减率失去意义，标记尺度不可识别（激发与手数无关）。样本太少，不可信。
- 观测模型（训练 69,870 条，留出 29,945 条）：留出对数似然 193,728，模板参数 191,354；4 轮未收敛。留出段成交标签的观测次数明显高于期望（如 `trade_s_v3` 129 对 37）：模板的成交速率没有拟合，也没有读 Hawkes 记忆。
- 两个延迟风险率：无数据、取保守先验。

卡点：

- 观测模型的无导数搜索每次评估都要重放全部记录（10 万条约 2–3 s），成本随参数数 × 记录数增长；3 分钟全量（51 万条）跑多轮要数小时。
- 公开数据里没有自己的成交、排队结果和延迟：这次产出的是只观测、不下单的发布包（没有干预、没有财富），价值函数恒为 0，误差项里声明的数值是“没有加风险动作”的占位说明，不是估计。要报价必须先有私有样本（审计 D2）。
- 价值函数的时间轴（0–0.2 s）与 WAL 时钟不对齐，这个包不能直接装进服务决策（审计 A8 的时间轴问题）。

## 逆向选择：估计、准入门、模型与配对对照（审计 C3、A7、A8）

以下全部离线，只读本机录制的 Kraken 公开 L2（`~/Projects/kraken-census/l2/run1`），不连接交易所、不读凭据。Binance 录制的同一套流程和结果见文末“Binance USDC 永续”一节；那里的排队、盘口失效和平仓规则已改成对策略不利的方向，下面 2026-11-13 Kraken 试跑的数字是改动前的工具得到的。回放里的挂单是假想的：不在真实队列里，不影响任何人，没有我们自己的排队位置和冲击，所以**所有数字都是上界**，也都**未经实网验证**，不能当作盈利证据。

### 1. 逆向选择估计（`markout-estimate`）

```sh
gzip -dc ~/Projects/kraken-census/l2/run1/kf/kf-20261113-0{1,2,3}-r1794533385.ndjson.gz \
  | $B markout-estimate --plan plan.json --l2 - --output estimate.json --gate gate.json
```

- 回放（`passive_replay`）逐行移植 `tools/market-census/l2book.py` 的盘口重建和保守排队估计（它的 QueueEstimate 单元测试在 Rust 里重跑了一遍）：挂单时同价位可见量全部排在我们前面；只有本方向、本价位的成交，以及在 `match_ms` 内没有成交对应的减量（先算作排在我们后面的人撤单）才减少前方量；只有成交证据才算成交。另加：挂单在决策后 `latency_ms` 才生效（生效时会穿价就拒绝，相当于 post-only），撤单也要 `latency_ms`。
- 按固定间隔在每侧、每个价位（改善 1 tick / 跟随 / 落后 1 tick）放假想单，成交后记录 1 s、5 s、60 s 的中间价位移，两种口径：相对挂单时的中间价（准入门用，和门里算的半价差相加不重复计算）、相对成交时的中间价（模型给成交记账用）。正号表示对挂单方有利。
- 格子：方向、相对本侧最优价的 tick 数、买一卖一价差（封顶）、盘口不平衡分箱、成交那笔的手数分箱；外部参考价偏离分箱在没有参考源时缺省；隐状态没有条件化（公开数据没有每笔成交的滤波后验），模型对所有隐状态用同一个位移。
- 每个格子：均值、按 300 s 时间块聚类的标准误、向声明的保守先验收缩后的均值（先验必须 ≤ 0，不允许“未知 = 有利”）、下界 = 收缩均值 − z × 标准误。时间块少于 `minimum_blocks` 的格子没有下界，准入门不放行。
- 样本外校准：按时间切开，前段拟合、后段报告每笔落在前段预测区间内的比例（名义值 = 区间宽度），以及后段格子均值不低于前段下界的格子数。
- 输出两个文件：估计（带输入的 sha256、计划 sha256）和准入表（`gate.json`，写明估计文件的 sha256，可直接放进 `core.fee_gate.adverse_selection`）。

### 2. 费用与逆向选择门

内核准入（`engine::State::fee_gate`，与离线回放共用 `adverse_selection::admit_passive_quote`）：半价差 + 报价所在格子各时间窗里最差的下界，必须严格大于 maker 费 + 安全边际（两条腿都算），否则不挂；没有表或没有格子同样不挂。测试：Kraken 基线（位移 −2.43 bp、费 2 bp）下 1 tick 价差的最优价挂单被拒；在测试夹具里人为给一个 +20 bp 的格子，费用本身不够的报价也被放行。

### 3. 写入模型

- `Program.adverse_selection`：每个自己成交的标签按估计里该方向、该价位的“相对成交时中间价”格子中最差的有界下界，作为成交后标记价的位移，成交的自融资财富按位移后的标记价记账（标记价坐标本身不跳：它是被观测条件化的特征，而且在值函数支持域下沿跳出会离开支持域）。
- `calibrate-release --adverse-selection estimate.json` 写入位移（不手抄），发布包 `artifact.adverse_selection_sha256` 绑定估计文件哈希，`calibration_version` 末尾带 `:as=<前 16 位>`。能下单的发布包必须为每个 maker 成交标签声明位移，否则构建拒绝。内核装载模型时要求准入表的估计哈希与模型相同。

### 4. 同数据配对对照（`paired-baseline`）

```sh
gzip -dc .../kf-20261113-0{4,5}-r1794533385.ndjson.gz \
  | $B paired-baseline --options paired.json --l2 - --gate gate.json --output paired-report.json
```

同一份回放、同一成本口径、同一排队模型跑：不交易、固定价差（两边跟随最优价）、库存敏感（加仓一侧每单库存后退 `inventory_skew_ticks`）、门过滤（固定价差，但每侧只在内核准入门放行时挂；**不是**发布包模型本身的决策），给了 `--estimate` 时再加“场景门过滤”（按估计里该场景格子的保守每笔净值挂单，内核没有这道门，只作研究）。按块记盯市财富，给出配对差的每块均值、每小时值、窗口内合计，以及每笔成交 1/5/60 s 后扣 maker 费的净值（bp）、成交笔数、库存时间分布。只报告回放窗口内的数字，不外推成每天。

2026-11-13 起，所有对被测策略有利的假设都改成了不利方向（上一轮审查问题 E、F）：

- 盘口失效（断线、序号缺口、成交漏记）时，挂着的和在途的假想单一律算作已按挂单价成交；盘口恢复后，这部分新增的敞口按“失效前的最优价”和“恢复后吃单扫价”中更差的那个平掉，并付 taker 费。以前是视为立即撤掉、不会成交。
- 回放结束时剩余库存按最后一个有效盘口吃对手价扫单平掉，付 taker 费；以前盘口失效时半价差按 0 计。taker 费率是显式输入 `taker_fee_millibp`（默认 4000，即 4 bp），报告里写成 `taker_fee_millibp_assumed`：这是输入假设，不是账户实测。
- 区间改成循环块自助法（块长 `bootstrap_block_lengths` 个记账块，默认 1、5、15、30），每个块长都报告，`bootstrap_95` 取其中最宽的那个；以前是对记账块独立重抽，忽略了库存跨块延续造成的相关。
- 每个策略在 `queue_models` 的每个排队模型下各跑一遍（见下文“排队位置的两个界”），配对差只在同一排队模型内比较。

### 本机试跑（2026-11-13，run1 录制 r1794533385，PF_XBTUSD，release 构建）

数据：run1 录制的 Kraken Futures 公开 L2，01–03 时文件（约 2.5 h 行情，解压后 5.3 GB）做估计，04–05 时文件（约 2.0 h；05 时文件是录制中断留下的截断 gzip，读到截断处为止）做配对对照，两段不重叠。设置：假想单 1 lot（0.0001 BTC，约 6.9 USD），每秒一组，最长挂 30 s，延迟 150 ms。

估计（估计文件 sha256 `ad4b4e59…`，准入表 `0c0eddd5…`）：放出 24,420 张假想单，成交 18,874 张，17,990 张三个时间窗都标上了（其余因盘口失效或录制结束丢弃）。跟随最优价、1 tick 价差、盘口偏卖的格子（各约 1,700–1,900 笔）：

| 方向 | 1 s | 5 s | 60 s |
|---|---|---|---|
| 买（相对挂单中间价） | −1.39 ± 0.09 bp | −1.59 ± 0.18 | −2.90 ± 0.64 |
| 卖（相对挂单中间价） | −1.37 ± 0.06 | −1.13 ± 0.13 | +0.60 ± 0.60 |

准入表 80 个格子的下界全部为负（−1.5 到 −7.7 bp）。样本外校准（后 30%，6,257 笔）：80% 预测区间实际只覆盖 65–70%；后段格子均值不低于前段下界的，1 s 为 71/73、5 s 为 66/73、60 s 只有 53/73（名义 95%）。也就是说下界在 60 s 上并不够保守，尾部比估计的重，区间偏窄。

配对对照（04–05 时，约 2.0 h，24 块；maker 2 bp / taker 5 bp）：

| 策略 | 挂单次数 | 成交 | 每笔 60 s 净值（扣费） | 窗口内盯市财富 |
|---|---|---|---|---|
| 不交易 | 0 | 0 | — | 0 |
| 固定价差 | 13,963 | 841 | −3.48 ± 0.31 bp | −1.97 USD |
| 库存敏感 | 14,520 | 818 | −3.52 ± 0.34 bp | −1.89 USD |
| 门过滤 | 47 | 3 | 样本太少 | +0.017 USD |

- 固定价差 − 不交易：每块 −0.082 USD，95% 区间 [−0.114, −0.053]。门过滤 − 固定价差：每块 +0.083，[+0.053, +0.116]——这只说明“不挂”比“亏着挂”好，不说明门过滤能赚钱：它只成交了 3 笔（都是价差异常宽的时刻），门过滤 − 不交易的区间是 [0.000, +0.002]。
- 换成 maker −1 bp（Kraken 最高返佣档）：固定价差每笔 −0.48 ± 0.31 bp，相对不交易每块 −0.010，区间 [−0.030, +0.005]，仍不显著为正；门过滤成交 5 笔，相对不交易 [−0.017, +0.008]。
- 结论与审计一致：在这份公开数据上，最优价被动挂单扣费后为负，门会拦下几乎所有报价。这是回放上界，真实成交只会更差（没有我们自己的排队和冲击）。

### 5. 第一份由数据产出、带挂单和撤单模板的发布包（审计 A8，部分完成）

> 2026-11-13 起，本节的 `release-template`（单侧买单模板）和 `release-decisions` 已删除，由文末“双侧相对坐标发布包”一节的 `calibrate-edge-release` 和 `paired-baseline --release` 取代；发布包格式升到 2。下面是改动前的记录。

流程（全部离线）：

```sh
$B release-template --input template-input.json --estimate estimate.json --output plan.json
gzip -dc .../kf-20261113-01-r1794533385.ndjson.gz \
  | $B export-training --service examples/kraken-shadow.json --spec spec.json --l2 - --output dataset.json --scratch <新目录>
$B calibrate-release --plan plan.json --dataset dataset.json --adverse-selection estimate.json --output build.json --report report.json
$B build-release --input build.json --output release.json && $B verify-release --input release.json
gzip -dc .../kf-20261113-0{4,5}-*.ndjson.gz | $B release-decisions --release release.json --l2 - --tick 1
```

- `release-template`（`release_template`）生成执行目录上的单个买单槽：特征 `BestBid`、`SlotPrice`、`MarkPrice`、风险预算；库存在 mode 里（0–2 lot）；有挂单和撤单模板。挂在最优买价、未成交的单，完全成交的强度取自估计回放（假想跟随买单的成交数 / 挂单秒数 = 0.079/s，是上界）；其他自有订单转移（发送、回执、撤单回执）用声明的先验 2/s，没有数据；公开批次 10/s、私有批次 1/s 也是声明值。没有运行奖励：单子只在成交时按合约 maker 费、对位移后的标记价记账。
- 这次用到的数据：估计用 01–03 时（约 2.5 h）；标记价拟合用 01 时（约 30 min，173.8 万条记录，1 个序列，签名只有 `book_delta`、`trade`、`mark+reference`）；决策回放用 04–05 时。
- 结果：`verify-release` 通过，产出 21 MB 的发布包（超过守护进程默认 4 MiB 的内联上限，审计 A8 要求的“单独文件、按哈希引用”还没做）。两笔自己成交的标签都写入了 −4.38 bp 的位移（估计里该方向、该价位最差的有界下界），`artifact.adverse_selection_sha256` = 估计文件 sha256，`prior_evidence_hash` = 数据集 sha256。八项误差都有值和来源：网格加密 0.685 USD（3 点轴太粗）、时间步减半 0.0014、截断 0（外扩前后没有变化）、其余五项为声明值（按一张单名义金额 6.9 USD 的 1–10 bp，证据哈希都指向估计文件，说明里写了理由），合计决策门要求的优势下界 ε = 1.41 USD。
- 回放决策（04–05 时，每秒 1 次，共 4,749 次，空仓状态，买价和官方标记价取回放值）：按发布包的决策门挂单 **0 次**；去掉误差边际时 4,743 次选择挂单，但最大优势只有 0.0006 USD，来自 3 点网格的线性插值（价值网格在买价远低于标记价的格点上很大），不是边际——这正是网格误差 0.685 USD 被计入、门把它拦下的原因。
- 没有做到、如实列出：
  - 没有改单模板（目录目前只支持挂单和撤单），只做了买单一侧、每单 1 lot。
  - 成交只建模“挂着且未成交的单被完全成交”；回执前成交、撤单途中成交的速率为 0，真发生时模型报不支持、不再加风险。
  - 标记价的布朗拟合（漂移 −0.15 tick/s、方差 103.8 tick²/s）只写进报告、没有写进模型：留出增量 99.92% 为 0，模型不适合；而且在截断的标记价轴边缘，向外的漂移会让那里的价值不受支持，误差估计无法进行。
  - 合约费率是假设的 Kraken 基础档（maker 2 bp / taker 5 bp），没有读任何账户，所以费率表标成不可用（`eligible = false`）：按这个包运行，内核的费用门本身就不放行任何报价。
  - 价值函数的时间轴是 0–10 s 的声明区间，没有按 WAL 时钟编排，也没有续期流程；没有在 venue_double 上跑满一个会话。
  - 网格只有 3 点，买价和标记价是两条独立的轴：应改成“标记价相对买价”的坐标并加密，才能让插值误差小到可用。

## Binance USDC 永续：被动挂单在真实录制上赚不赚（2026-11-13）

全部离线：只读东京服务器录下的 Binance USD-M 公开行情，本机不向任何交易所发请求、不读凭据。回放里的单子都是**假想单**：不在真实队列里，不影响任何人，没有冲击。maker 费按 0 计（部署裁决：计划输入，运行时按账户费率表核对），另给 +0.5 bp 的敏感性。**未经实网验证**。

### 结论（大白话）

**亏。** 六个品种、三种排队假设下，只要真的挂了单（固定价差、按库存调整），在后 1 小时的对照段上全部亏钱；两种“过门才挂”的做法一次也没挂，等于不交易。准入表里没有任何一个能在挂单前看到的场景，保守下界是正的。

- 每笔成交 1 秒后按中间价算，扣 0 手续费：最有利的排队假设（排在最前）下 −0.47 到 −0.83 bp，最不利的（排在最后）下 −0.89 到 −1.54 bp。
- 固定价差挂一单约 70–100 USDC，对照段每小时 −0.4 到 −22 USDC（平仓后，见表 2）；只有 DOGE 在“排在最后”下的区间含 0（−0.4 USDC/h，[−5.3, +4.4]），因为它一小时只成交约 380 笔，每笔仍是 −1.5 bp。
- maker 费 +0.5 bp 时每笔再差 0.50 bp，每小时多亏 1.5–15 USDC。
- 三个问题：(a) 没有。(b) 因此没有机会，折合 0 USDC/小时。(c) 没有一个品种适合以赚钱为目的部署；如果必须选一个只为收集自己的成交数据（审计 D2）做最小规模试运行，选 SOLUSDC，理由见末尾。

### 这些数字是上界还是下界

- “排在最前”的每笔净值是**上界**：排队位置按最有利的取，而且假想单没有冲击、不会让别人改变行为、延迟固定 150 ms。真实的每笔净值不会比它好。它在六个品种上都是负的（只有 SOL 的 60 s 一个窗口是 +0.09±0.17），所以“亏”的结论不依赖排队位置。
- “排在最后”的每笔净值是排队方面的不利界，但**不是**真实结果的下界：我们自己的单子可能被针对性地吃掉（自有毒性，审计 D2）、真实延迟可能更长，这些都会更差。
- 每小时净值两个排队界都不构成上下界：它还乘以成交笔数（排在最前成交更多、每笔又是负的，所以常常亏得更多）。另外，盘口失效时按“挂着的单都已成交、恢复后按最差价平仓”记账，回放结束按吃单扫价并付 4 bp taker 费平仓，这两条都朝对策略不利的方向。

### 数据与切分

| 文件 | 内容 | sha256（.gz） |
|---|---|---|
| `bn-20261113-04-r1794542482.ndjson.gz` | /public：depth@100ms、bookTicker、REST 深度快照标记 | `76bcb9cd37ced8c5…` |
| `bn-20261113-05-r1794542482.ndjson.gz` | 同上 | `585d54a4ea11bb4b…` |
| `bn-20261113-06-r1794542482.ndjson.gz` | 同上 | `b78e7df82389a66e…` |
| `bnm-20261113-04-r1794542482.ndjson.gz` | /market：aggTrade、markPrice@1s | `01344d00964d41ad…` |
| `bnm-20261113-05-r1794542482.ndjson.gz` | 同上 | `62bb9951795cb653…` |
| `bnm-20261113-06-r1794542482.ndjson.gz` | 同上 | `2da881bfecba1b0c…` |

- 估计段：04、05 时文件（04:08–06:00 UTC，约 1.98 h），决策只取 06:00:00 UTC（`until_ms` = 1794549600000）之前，60 s 窗口会越过它的样本丢掉（实际丢 0 个）。工具记录的解压后输入 sha256：bn `30d83cfe94b03e09…`、bnm `b0209219d371237f…`。
- 对照段：06 时文件（06:00–07:00 UTC，1.00 h），决策和挂单只从 06:00:00 起（`from_ms`）。解压后 sha256：bn `f9c5297f218e…`、bnm `206c2f0e5dd4…`。两段不重叠，对照段的数据不进入任何估计量；`markout-validate` 按两段的时间窗核对这一点（小时文件交界处有约 100 ms 的交易所时间重叠，窗口保证不会重复使用）。
- 盘口按官方 lastUpdateId/U/u/pu 规则由生产解码器（`MarketAdapter`）和生产盘口（`mm_core::facts::Book`）重建，`binance_recording` 只负责合并两个文件、按生产规则在快照到手前缓存深度增量。
- 录制本身的缺陷，如实计入：每小时各有一次断线重连（05 时那次是采集器落后 8.9 s 主动断开）；BTCUSDC、ETHUSDC 的盘口会漂出 1000 档 REST 快照的覆盖范围（`best prices outside known coverage`），采集器只在缺口和每 900 s 才重新取快照，所以盘口在对照段分别有 844 s、505 s 处于失效（估计段 1731 s、36 s）。生产上会立即重取快照。失效期间按上面的不利规则处理（挂着的单算成交、恢复后按最差价平仓），样本也因此少了。其余四个品种失效 2–4 s/小时。
- 合约单位不是从 exchangeInfo 读的（本机连不上 Binance），而是从录制里每一档价格和数量推出来的：价格小数位与最小价位、数量小数位与最小数量单位如下表，所有档位都落在这个网格上（不落在网格上的价位会被生产盘口拒绝）。

| 品种 | 价格小数 / 价位 | 一档 ≈ bp | 数量小数 | 假想单大小 | 跟随最优价时排在前面的平均可见量 |
|---|---|---|---|---|---|
| BTCUSDC | 1 / 0.1 | 0.015 | 3 | 0.001 BTC（≈68 USDC） | 0.31 BTC |
| ETHUSDC | 2 / 0.01 | 0.05 | 3 | 0.05 ETH（≈96） | 7.9 ETH |
| SOLUSDC | 4 / 0.01 | 1.28 | 2 | 1.00 SOL（≈78） | 159 SOL |
| XRPUSDC | 4 / 0.0001 | 1.0 | 1 | 100.0 XRP（≈100） | 2,508 XRP |
| BNBUSDC | 3 / 0.01 | 0.16 | 2 | 0.15 BNB（≈95） | 2.8 BNB |
| DOGEUSDC | 6 / 0.00001 | 1.58 | 0 | 1500 DOGE（≈95） | 30,890 DOGE |

### 排队位置的两个界

假想单不在录制里，排在第几位不知道。`queue` / `queue_models` 有三种：

- `back`（排在最后）：挂单时该价位的可见量全排在前面，只有在该价位成交的量（按不含 RPI 的 `nq`）才让我们前移，撤单一律不算前移。成交最少，而且留下来的成交都是把整个价位吃穿的那种：这是**每笔净值的不利界**。
- `front`（排在最前）：该价位的任何一笔成交都先成交我们。成交最多，包括只是碰了一下价位的成交：这是**每笔净值的有利界**。
- `estimate`：`l2book.py` 的估计（撤单先算在后面的人头上），落在两界之间。

两个界都**不**约束总盈亏：总盈亏还乘以成交笔数，排在最前成交更多，每笔又是负的，所以总亏损可能更大（BTC、ETH、SOL、XRP 都是这样）。穿价成交在三种模型下都算全部成交。在这六个品种上，`estimate` 和 `back` 几乎完全一样：30 秒内大多数假想单是被穿价成交的，排队前移几乎不起作用。

### 表 1：估计段，每笔成交后的中间价相对挂单价（bp，未扣费；跟随最优价、价差 1 档的门格子按样本数汇总）

正号表示对挂单方有利。三列依次是成交后 1 s、5 s、60 s；“最好的格子下界”是这些格子里最好的那个“三个窗口中最差的下界”（下界 = 收缩到 −1 bp 先验后的均值 − 1.645 × 按 300 s 时间块聚类的标准误）。

| 品种 | 排在最后 | estimate | 排在最前 | 最好的格子下界（最后 / 最前） |
|---|---|---|---|---|
| BTCUSDC | −0.80 / −0.82 / −0.81 | −0.80 / −0.82 / −0.81 | −0.53 / −0.54 / −0.46 | −1.04 / −0.76 |
| ETHUSDC | −0.86 / −0.89 / −0.80 | −0.86 / −0.89 / −0.80 | −0.74 / −0.75 / −0.68 | −1.36 / −1.24 |
| SOLUSDC | −1.56 / −1.45 / −1.57 | −1.53 / −1.42 / −1.53 | −0.72 / −0.62 / −0.66 | −2.49 / −1.53 |
| XRPUSDC | −1.59 / −1.50 / −1.52 | −1.58 / −1.49 / −1.50 | −1.19 / −1.06 / −1.09 | −2.48 / −2.25 |
| BNBUSDC | −0.98 / −1.05 / −1.06 | −0.98 / −1.05 / −1.04 | −0.90 / −0.96 / −0.93 | −2.19 / −2.14 |
| DOGEUSDC | −2.21 / −2.18 / −2.28 | −2.17 / −2.14 / −2.24 | −1.56 / −1.55 / −1.85 | −2.99 / −2.85 |

按场景维度汇总（排在最后，估计段，所有格子按样本数加权的均值 1 s / 5 s / 60 s，括号里是样本数；汇总后的下界不能由格子下界合成，全分辨率的格子、均值和下界在估计文件的 `from_price.cells` / `scenario_cells` / `gate_cells` 里）：

| 维度 | BTCUSDC | SOLUSDC | DOGEUSDC |
|---|---|---|---|
| 买单被成交 | −0.83 / −0.75 / −0.14 (7317) | −1.50 / −1.34 / −1.11 (9324) | −2.11 / −1.95 / −1.67 (8738) |
| 卖单被成交 | −0.81 / −0.93 / −1.49 (7521) | −1.61 / −1.59 / −2.09 (9359) | −2.46 / −2.63 / −3.13 (8411) |
| 改善 1 档 | −1.44 / −1.20 / −0.82 (20) | 样本 1 | −1.80 / −1.70 / −1.38 (132) |
| 跟随最优价 | −0.80 / −0.83 / −0.81 (7407) | −1.56 / −1.45 / −1.57 (9597) | −2.21 / −2.19 / −2.28 (8906) |
| 落后 1 档 | −0.83 / −0.86 / −0.84 (7411) | −1.54 / −1.49 / −1.63 (9085) | −2.36 / −2.39 / −2.52 (8111) |
| 价差 1 档 | −0.82 / −0.84 / −0.82 (14776) | −1.55 / −1.47 / −1.60 (18678) | −2.28 / −2.27 / −2.39 (16701) |
| 价差 2 档 | 样本 6 | 样本 5 | −2.27 / −2.74 / −2.46 (442) |
| 本侧盘口厚（不平衡 > 0.6） | −0.80 / −0.84 / −0.84 (3471) | −1.52 / −1.39 / −1.05 (2791) | −2.29 / −2.23 / −2.64 (4386) |
| 本侧盘口薄（< −0.6） | −0.87 / −0.84 / −0.86 (2927) | −1.55 / −1.44 / −1.79 (2908) | −2.24 / −2.25 / −2.27 (4370) |
| 距上次中间价变动 < 100 ms | −0.81 / −0.90 / −0.62 (2812) | −1.55 / −1.41 / −1.13 (2659) | −2.24 / −2.24 / −2.07 (3286) |
| 100 ms–1 s | −0.82 / −0.80 / −0.68 (9065) | −1.58 / −1.47 / −1.41 (9813) | −2.28 / −2.28 / −2.23 (7934) |
| 1–10 s | −0.83 / −0.89 / −1.27 (2920) | −1.53 / −1.47 / −2.10 (6158) | −2.30 / −2.31 / −2.71 (5874) |
| 成交那笔 < 1 单 | −0.30 / +0.09 / +2.58 (44) | −1.12 / −0.90 / −0.44 (3686) | −2.45 / −2.43 / −3.02 (8478) |
| 1–10 单 | −0.88 / −0.89 / −0.69 (6281) | −1.60 / −1.48 / −2.18 (7516) | −2.24 / −2.26 / −1.42 (6422) |
| 10–100 单 | −0.70 / −0.72 / −0.77 (4629) | −1.75 / −1.76 / −1.75 (5962) | −1.83 / −1.87 / −2.78 (2181) |
| ≥ 100 单 | −0.87 / −0.93 / −1.14 (3884) | −1.61 / −1.62 / −0.97 (1519) | −0.63 / +1.00 / −2.03 (68) |

ETH、XRP、BNB 以及“排在最前”的同样汇总，都由估计文件 `from_price.cells` 按样本数加权得到（成交量维度以外的不平衡按挂单一侧换算：本侧厚 = 本侧可见量远大于对侧）。“成交那笔的大小”在挂单前看不到，只用于描述，不用于准入。所有维度、所有取值都是负的，只有样本几十笔以内的格子偶尔为正，它们的下界都是负的。

### 表 2：对照段（06 时，1.00 h），四种做法，maker 0，taker 4 bp（输入假设）

每笔净值 = 成交后 h 秒中间价相对成交价（含吃到的半价差）减 maker 费，均值 ± 按 60 s 时间块聚类的标准误。每小时净值是平仓（扫最后有效盘口、付 taker 费）之后的盯市财富。区间是相对“不交易”的每小时差的 95% 循环块自助法区间，块长 1、5、10、20 个 60 s 块里取最宽。“过准入表才挂”（内核门）和“场景门”在六个品种、三种排队下都一次也没挂单，所以等于不交易（每小时 0，区间 [0, 0]）。库存上限 5 单。

| 品种 | 排队 | 做法 | 成交/h | 每笔 1 s | 每笔 5 s | 每笔 60 s | USDC/h | 95% 区间 | 盲成交 |
|---|---|---|---|---|---|---|---|---|---|
| BTCUSDC | 最后 | 固定价差 | 1669 | −0.90±0.04 | −0.87±0.07 | −0.66±0.17 | −9.80 | [−14.0, −5.9] | 2 |
| BTCUSDC | 最后 | 按库存调整 | 1638 | −0.94±0.04 | −0.88±0.07 | −0.71±0.17 | −9.63 | [−13.2, −6.0] | 3 |
| BTCUSDC | 最前 | 固定价差 | 2753 | −0.57±0.03 | −0.54±0.06 | −0.44±0.11 | −11.16 | [−16.1, −6.7] | 4 |
| ETHUSDC | 最后 | 固定价差 | 2312 | −0.89±0.04 | −0.85±0.08 | −0.72±0.14 | −21.73 | [−26.9, −15.9] | 1 |
| ETHUSDC | 最后 | 按库存调整 | 2264 | −0.91±0.04 | −0.83±0.07 | −0.65±0.14 | −20.13 | [−24.6, −15.0] | 1 |
| ETHUSDC | 最前 | 固定价差 | 3449 | −0.57±0.03 | −0.54±0.06 | −0.44±0.10 | −20.95 | [−27.4, −15.1] | 1 |
| SOLUSDC | 最后 | 固定价差 | 730 | −1.32±0.08 | −1.18±0.14 | −1.17±0.32 | −7.72 | [−11.8, −3.6] | 0 |
| SOLUSDC | 最后 | 按库存调整 | 576 | −1.32±0.08 | −1.11±0.12 | −1.39±0.29 | −6.34 | [−8.5, −4.4] | 0 |
| SOLUSDC | 最前 | 固定价差 | 2918 | −0.47±0.04 | −0.34±0.06 | +0.09±0.17 | −10.77 | [−14.9, −6.7] | 0 |
| XRPUSDC | 最后 | 固定价差 | 893 | −1.33±0.07 | −1.24±0.12 | −1.15±0.26 | −8.67 | [−13.5, −3.6] | 0 |
| XRPUSDC | 最后 | 按库存调整 | 735 | −1.31±0.07 | −1.20±0.12 | −1.13±0.21 | −7.38 | [−9.7, −5.4] | 0 |
| XRPUSDC | 最前 | 固定价差 | 2427 | −0.79±0.05 | −0.75±0.08 | −0.37±0.18 | −14.45 | [−19.0, −9.3] | 0 |
| BNBUSDC | 最后 | 固定价差 | 1711 | −1.07±0.06 | −1.22±0.10 | −1.27±0.23 | −19.50 | [−24.7, −14.0] | 0 |
| BNBUSDC | 最后 | 按库存调整 | 1571 | −1.06±0.06 | −1.18±0.10 | −1.27±0.21 | −17.58 | [−21.8, −13.7] | 0 |
| BNBUSDC | 最前 | 固定价差 | 3194 | −0.83±0.05 | −0.95±0.08 | −0.93±0.17 | −19.29 | [−22.9, −15.6] | 0 |
| DOGEUSDC | 最后 | 固定价差 | 380 | −1.54±0.13 | −1.68±0.27 | −1.26±0.51 | −0.44 | [−5.3, +4.4] | 0 |
| DOGEUSDC | 最后 | 按库存调整 | 330 | −1.51±0.12 | −1.65±0.22 | −1.52±0.57 | −3.89 | [−6.2, −1.7] | 0 |
| DOGEUSDC | 最前 | 固定价差 | 1729 | −0.66±0.05 | −0.61±0.11 | −0.48±0.28 | −5.94 | [−11.4, −0.9] | 0 |

- 库存分布（固定价差，排在最后，按时间）：空仓只占 3–11%，顶在 ±4、±5 单的时间占 33–56%（BTC 56%、DOGE 50%）；按库存调整把顶格时间压到 0–31%，空仓升到 7–31%，每小时少亏一点，但仍是负的。完整分布在报告的 `inventory_time_share`。
- 块长敏感性（固定价差 − 不交易，排在最后，每小时）：BTC 块长 1/5/10/20 分别是 [−13.7, −6.5]、[−14.0, −5.9]、[−13.2, −6.3]、[−11.7, −7.8]；ETH [−26.6, −17.3]、[−26.9, −15.9]、[−26.5, −16.8]、[−26.2, −17.2]；DOGE [−5.3, +4.4]、[−5.2, +4.3]、[−4.8, +4.2]、[−5.0, +3.7]。对块长不敏感，结论不变。只有 1 小时（60 块），块长 20 只剩 3 块一组，区间本身也不稳，所以取最宽。
- 盲成交：盘口失效时按上面的不利规则算作已成交的单数（BTC、ETH 的失效最长）。
- SOLUSDC 排在最前时 60 s 每笔是 +0.09±0.17，但 1 s、5 s 都是负的，每小时 −10.8，不算机会。

maker 费 +0.5 bp（`paired-*-fee500.json`）：每笔净值整体下移 0.50 bp，例如 BTC 排在最后 1 s 从 −0.90 变成 −1.40，每小时从 −9.80 变成 −15.52 [−20.2, −10.4]；SOL −7.72 → −10.49；DOGE −0.44 → −1.99 [−6.9, +2.9]；ETH −21.73 → −32.59。没有任何组合变正。

### 表 3：准入表能不能挑出赚钱的场景（`markout-validate`）

场景格子 = 挂单前能看到的全部条件：方向、相对本侧最优价几档（改善 1 / 跟随 / 落后 1）、买一卖一价差（1、2、≥3 档）、盘口不平衡五档、距上次中间价变动的时间四档。判为“机会”必须同时满足：估计段每个窗口（1/5/60 s）的保守下界都高于 maker 费 + 0.1 bp 安全边际；对照段同一格子每个窗口的均值都高于 maker 费。

| 品种 | 有下界的场景格子 | 估计段为正（三种排队 × maker 0 / 0.5） | 且对照段为正 | 估计段最好的格子下界（最后 / 最前） |
|---|---|---|---|---|
| BTCUSDC | 60 | 0 | 0 | −0.98 / −0.68 |
| ETHUSDC | 66 | 0 | 0 | −0.82 / −0.66 |
| SOLUSDC | 60 | 0 | 0 | −1.99 / −0.92 |
| XRPUSDC | 119 | 0 | 0 | −1.41 / −1.21 |
| BNBUSDC | 78 | 0 | 0 | −1.36 / −1.36 |
| DOGEUSDC | 96 | 0 | 0 | −1.27 / −0.92 |

内核的门格子（不分“距上次变动时间”）同样一个为正的都没有，所以“过准入表才挂”在对照段一次也没挂。

### 三个问题的回答

- **(a) 有没有任何一个品种、任何一组挂单前可观察的条件，保守下界为正且对照段验证为正？** 没有。6 个品种 × 3 种排队假设（每种排队约 480 个有下界的场景格子），估计段为正的格子数是 0（maker 0 时也是 0），对照段验证自然也是 0。即使只看均值、不看下界，按场景汇总后也没有一个维度取值是正的。
- **(b) 每小时多少次机会、能挂多大、折合多少 USDC？** 没有机会，0 次，0 USDC/小时。作为参照：按跟随最优价时可见量的 1% 挂单（BTC 0.003、SOL 1.6、DOGE 309 个），每小时也只是在负的每笔净值上多成交而已。
- **(c) 哪一个最适合作为唯一部署的币对？** 没有一个适合以赚钱为目的部署：在 0 maker 费下没有一个品种、一个场景是正的，部署只会按上表的速度亏钱。如果为了拿到公开数据给不了的东西（自己的排队位置、成交毒性、延迟，审计 D2）必须选一个做最小规模、限时的试运行，选 **SOLUSDC**：
  - 价位大（1.28 bp）、价差几乎总是 1 档、最优价排队长（平均约 159 SOL），这类市场是靠排队优先权赚价差的地方。两个排队界相差大：对照段每笔 1 s 从排在最后的 −1.32 bp 到排在最前的 −0.47 bp（DOGE 相差 0.88 bp，与 SOL 的 0.85 相当，但 DOGE 排在最前时 5 s、60 s 仍是 −0.61、−0.48，SOL 是 −0.34、+0.09；DOGE 成交也少得多）。真正的排队位置正是决定盈亏的未知量，在这里自己的成交数据最有信息量。
  - 录制里盘口失效最少：对照段 2.7 s/小时。BTC 是 844 s，ETH 是 505 s。
  - 每小时亏损在可控范围：排在最后 −7.7 USDC/h（一单约 78 USDC）。
  - BTC、ETH 的价位只有 0.015、0.05 bp，几乎没有价差可吃，盈亏完全由成交后的逆向变动决定，排队位置改善不了多少。
  - 这只是“最便宜的学习对象”，不是盈利判断。

### 与统筹测量（`~/Projects/kraken-census/study2/bn_markout.py`）的差异

在本机重跑它（04 时文件）得到 60 s：BNB −0.57、BTC −1.21、DOGE −1.31、ETH −0.84、SOL −0.40、XRP −1.22 bp。与本节同号、同一量级，数值不同的原因：

1. 它把每一笔打在最优价上的 aggTrade 都当作我们的成交，并按名义金额加权，大单权重大；本节每秒在每侧放一张假想单，每张单最多成交一次，按笔等权。它的口径接近“排在最前”，本节的“排在最前” 60 s 是 BTC −0.46、ETH −0.68、SOL −0.66、XRP −1.09、BNB −0.93、DOGE −1.85（估计段）。BTC、ETH、XRP 上它更差，SOL、BNB、DOGE 上本节更差。可能的原因（没有逐项拆开验证）：大单的名义金额加权让它在 BTC、ETH 上更差；本节的假想单挂满 30 秒都不改价，价格回落穿过时整单成交，这类成交毒性高，让大价位品种更差。
2. 本节有 150 ms 的挂单和撤单延迟，生效时会穿价的单按 post-only 拒绝；它没有延迟。
3. 本节用 2 小时估计段，按交易所成交时间 `T` 和生产盘口算中间价；它只用 04 时，用 bookTicker 的中间价。
4. 本节还给了“排在最后”的不利界（估计段 1 s 比“排在最前”差 0.08–0.84 bp），以及对照段上的策略级结果（平仓、盲成交、库存）。它只有单一口径。

### 导出训练数据（3 小时，Binance）

`export-training --market` 现在直接读 Binance 两个录制文件（盘口经生产会话和内核）。在同一台机器、同时有其他编译的情况下，04–06 时 3 小时的导出时间分别是 BTC 186 s、ETH 312 s、SOL 65 s、XRP 29 s、BNB 62 s、DOGE 24 s，全部完成（数据集 sha256 前 16 位：BTC `0f0d7bd90a351bea`、ETH `b521fc3826163979`、SOL `5a41949da21030b4`、XRP `6c6fe550627f5613`、BNB `9c15242aa2f1c5a8`、DOGE `9526c3297bbb6c13`）。Kraken 录制在盘口失效期间不再逐条提交只会重复“盘口无效”的增量（生产会重连，不会继续喂这些增量），数据集内容不变、跳过的条数记在 `breaks.skipped_book_delta_while_invalid`。这项改动在 Kraken 上只用单元/回放测试验证，没有重新计时 3 小时的 Kraken 录制。

### 复现

二进制：提交 `524d695` 的 `cargo build --locked --release`（本节之后的提交只改文档）。下面是 SOLUSDC 的计划；其他品种只换 `symbol`、`tick`（价位，价格单位）、`lot`（数量最小单位）、`units`（上面单位表）、`order_lots`（上面单子大小）、成交量分箱 `volume_lots` = [1, 10, 100] × `order_lots`，配对选项的库存上限 `maximum_inventory_lots` = 5 × `order_lots`：

```json
{"sampling":{"symbol":"SOLUSDC","tick":0.01,"lot":0.01,"order_lots":100.0,"interval_ms":1000,"maximum_rest_ms":30000,
  "levels":[1,0,-1],"match_ms":2000,"latency_ms":150,"horizons_s":[1.0,5.0,60.0],
  "bins":{"imbalance_permille":[-600,-200,200,600],"spread_cap":3,"volume_lots":[100.0,1000.0,10000.0],
          "reference_bp":[],"since_change_ms":[100,1000,10000]},
  "queue":"back","units":{"price_decimals":4,"quantity_decimals":2,"tick":100,"lot":1},"until_ms":1794549600000},
 "options":{"horizons_s":[1.0,5.0,60.0],"block_ns":300000000000,"z":1.645,"prior_mean_bp":-1.0,"prior_samples":20.0,
            "minimum_blocks":6,"interval":[0.1,0.9],"holdout_fraction":0.3}}
```

对照段计划相同，只是把 `until_ms` 换成 `"from_ms":1794549600000`；`queue` 取 `back`、`estimate`、`front` 各一份。配对选项（SOLUSDC，maker 0）：

```json
{"symbol":"SOLUSDC","tick":0.01,"lot":0.01,"order_lots":100.0,"maximum_inventory_lots":500.0,"inventory_skew_ticks":1,
 "match_ms":2000,"latency_ms":150,"maker_fee_millibp":0,"taker_fee_millibp":4000,"gate_margin_millibp":100,
 "block_ms":60000,"bootstrap":2000,"seed":7,"markout_s":60.0,"per_fill_horizons_s":[1.0,5.0,60.0],
 "bootstrap_block_lengths":[1,5,10,20],"queue_models":["estimate","back","front"],
 "units":{"price_decimals":4,"quantity_decimals":2,"tick":100,"lot":1},"from_ms":1794549600000}
```

每个品种 s、每种排队 q：

```sh
D=~/Projects/kraken-census/l2/server-bn R=r1794542482
X="target/release/exchange-connectors --venue binance --environment live --symbol $s --maximum-bytes 268435456"
# 估计段（04–05 时）与对照段（06 时）
$X markout-estimate --plan plan-$s-$q.json \
  --l2 <(gzip -dc $D/bn-20261113-04-$R.ndjson.gz $D/bn-20261113-05-$R.ndjson.gz) \
  --market <(gzip -dc $D/bnm-20261113-04-$R.ndjson.gz $D/bnm-20261113-05-$R.ndjson.gz) \
  --output est-$s-$q.json --gate gate-$s-$q.json
$X markout-estimate --plan plan-ctl-$s-$q.json \
  --l2 <(gzip -dc $D/bn-20261113-06-$R.ndjson.gz) --market <(gzip -dc $D/bnm-20261113-06-$R.ndjson.gz) \
  --output ctl-$s-$q.json --gate ctlgate-$s-$q.json
for fee in 0 500; do
  $X markout-validate --estimate est-$s-$q.json --control ctl-$s-$q.json \
    --maker-fee-millibp $fee --margin-millibp 100 --output val-$s-$q-fee$fee.json
done
# 对照段四种（加场景门五种）做法，三种排队；门用排在最后的估计
for fee in 0 500; do
  $X paired-baseline --options paired-$s-fee$fee.json \
    --l2 <(gzip -dc $D/bn-20261113-06-$R.ndjson.gz) --market <(gzip -dc $D/bnm-20261113-06-$R.ndjson.gz) \
    --gate gate-$s-back.json --estimate est-$s-back.json --output paired-$s-fee$fee.json
done
# 训练数据导出（3 小时）
$X export-training --service service-$s.json --spec spec-$s.json \
  --l2 <(gzip -dc $D/bn-20261113-04-$R.ndjson.gz $D/bn-20261113-05-$R.ndjson.gz $D/bn-20261113-06-$R.ndjson.gz) \
  --market <(gzip -dc $D/bnm-20261113-04-$R.ndjson.gz $D/bnm-20261113-05-$R.ndjson.gz $D/bnm-20261113-06-$R.ndjson.gz) \
  --output dataset-$s.json --scratch scratch-$s
```

（`<(gzip -dc a b c)` 里不要用 `0{4,5,6}` 花括号：bash 会把它展开成三个进程替换。）

估计文件 sha256 前 16 位（排在最后）：BTC `315528fa36fa726d`、ETH `2f59f46682c0e413`、SOL `775b2b36289f0f77`、XRP `80634b266b463b6a`、BNB `b6520d512eeddf38`、DOGE `5e508e0c3e68f4f6`；配对报告里的 `gate_sha256` 与之相同。

## 双侧相对坐标发布包：SOLUSDC 上由数据构建、能做决策（2026-11-13）

全部离线：只读东京服务器录下的 Binance USD-M 公开行情，本机不连交易所、不读凭据。回放里的单子是**假想单**（不在真实队列里，没有冲击），**未经实网验证**。

### 结论（大白话）

这一版的包能正常做决策了：两边都能挂、能撤，成交按订单自己的价格记账，价格会动，时间轴跟着运行时钟走，一个包能一直跑下去。问题不在包了，在市场：在 SOLUSDC 06 时这一小时里，这个包一次都没挂单。原因不是误差门拦住，是模型自己算出来“挂单不如不挂”。每次空仓决策，“现在在最优价挂单”的价值都比“不动”低。中位数低 1.6e-5 USDC，最好的一次也低 5.0e-6 USDC，按单位 1 张（0.01 SOL）算。去掉全部误差边际也一样，挂单 0 次。

这和上一步的测量一致：按最优价挂单，成交后不利的价格移动（估计段最差有界下界约 −3.5 bp，约 3.6 tick）比挂单相对标记价的优势大。买侧优势约 1.27 tick，卖侧约 −0.27 tick（标记价比盘口中间价高约 0.76 tick）。所以不挂单就是正确决定。同一小时、同一单位的固定价差做法每小时亏 0.054 USDC（排在队首的假设下亏 0.067）。包比它每小时多 0.054 USDC，区间不含 0，靠的就是不交易。

另外，包里有三项误差估计不出来：动作限制、信念压缩、模型结构。按规则它们保持“未知”，所以即使模型想挂，现在的门也不会放行新风险。

### 包的结构（审查 A、B、G、H 和遗留项）

- **坐标**：`QuoteEdge{bid} = 标记价 − 买价`，`QuoteEdge{ask} = 卖价 − 标记价`（tick）。该侧有活单时价格取活单价，没有时取该侧最优价；另有一个风险预算轴。不再有绝对价格轴：上一轮的 3 点“买价 × 标记价”网格正是 1.41 USD 插值误差的来源。
- **价格动态（写进了模型，不只是报告）**：
  - 某侧没有活单时，edge 按 OU 过程变化，在 1 s 采样序列上拟合（`fitting::fit_mean_reverting_sampled`）：买侧 κ=0.413/s、θ=1.266 tick、σ²=3.45 tick²/s；卖侧 κ=0.413、θ=−0.266、σ²=3.45。留出段 1σ/1.96σ 覆盖 0.817/0.958（名义 0.683/0.950），尾部比正态窄、峰更尖，有失配。
  - 某侧有活单时，订单价不动、标记价动：edge 的方差取标记价扩散，在 1 s 采样上拟合，σ²=1.10 tick²/s，留出覆盖 0.872/0.964。
  - 标记价漂移方向未知，所以不放进 edge。改为对任何持仓按 `|q| × (|μ| + 2se) = |q| × 0.0367 tick/s` 收费，向不利方向取。
  - 截断轴两端的漂移和方差乘以一个在端点恰为 0 的因子（`compile::edge_taper`）。截断误差估计会在外扩后的轴上重建模型，所以它测的是“边界放在哪里”，现在不再恒为 0。本包的截断误差是 7.5e-5 USDC。
- **成交**：活单的成交强度为 `λ_join·exp(−k(e−θ))`，λ_join 和 k 来自估计回放：每秒 0.068，k 约 0.46/tick。每笔成交按订单自己的 edge 记账（`compile::EdgeWealthAttachment`）。逆向选择按估计里该方向最差的有界下界，重估成交后的全部库存：买 −3.51 bp，卖 −3.59 bp，按标记价支持域里更不利的一端换算。maker 费 0（计划输入）。到时域末尾按 4.83 tick（空侧 edge 的训练段 95% 分位）加 taker 4 bp 平仓。
- **执行状态**：双侧各一张单，单位 1 张（0.01 SOL），库存 −1…1，目录 300 个 mode。每条未决命令都带方向，所以两侧的同类命令不再合并。已发送未确认、撤单中成交、回执前成交都在律里。新增“内核扣着没发的挂单”状态 `post-waiting`（`CommandStatus::Waiting`：健康过期或报价门拒绝）。
- **改单**：用“撤单再挂”代替。模型先撤单，执行状态一变就立即重新决策，撤单回执之后可以再挂。和改单相比，代价是：这一侧空一个回执往返的时间；两个请求而不是一个；失去排队位置。Binance 改价本来也会失去排队位置，而模板只挂在最优价，所以替换总是换到新价格。
- **时间轴与续期**：采用后退时域。模型与时间无关，`belief_qvi::Model` 的算子都不读时间，所以每次线上决策都在固定的值时间（时域起点，剩余 6 s）上做，复核时刻再换回内核时钟（`qvi_runtime::Clock`）。包只受 `expires_ns` 限制，能连续运行。时域截断的误差记在 `event_tail`，做法是把时域加倍重解：本包是 5.2e-4 USDC，是已知误差里最大的一项。续期就是用新数据重跑同一条流水线：导出 → `calibrate-edge-release` → `build-release` → `verify-release`。之后在空仓状态下停机，用新包和新的 WAL 重新启动。内核一个 WAL 只装一个包，不支持热替换。
- **误差来源（审查 A）**：发布包格式升到 2，包里带着自己的 `program` 和误差输入 `errors`。
  - `validate()` 不求解，只检查：模型、绑定、目录、网格、时钟都是 program 编译出来的；三项数值误差只能是“本网格、本时间步”的重解来源；声明项必须与输入一字不差。
  - 把计算项改写成声明项、再重算哈希的伪造包会被 `validate` 拒绝。只伪造测得变化的包能通过结构检查，但会被 `verify-release` 的完整重建拒绝。两种情况都有测试：`release_errors.rs`。
  - 守护进程加载时只做结构检查，不重解；部署前必须先跑 `verify-release`。
- **五项声明误差（审查 G）**：
  - `statistical`：把拟合参数移动 2 个标准误后重解。成交强度相对标准误 1/√4880（Poisson）；两侧 OU 均值各移 2×0.0655 tick。结果 8.8e-6 USDC。标记价方差和衰减率 k 没有扰动，这一项偏小。
  - `event_tail`：时域加倍，5.2e-4 USDC。
  - `action_restriction`、`belief_compression`、`structural`：保持**未知**，各自写明原因。分别是：没有求解更丰富的动作集；只有一个隐状态，没有可比的潜在状态模型；没有自有成交（D2）。按设计，门因此不新增风险。
- **大小（审查 5）**：
  - 发布包 5.14 MB：program 1.01 MB，artifact 4.12 MB（模型 2.04 MB，价值表 3 个切片 2.04 MB）。
  - 只发布线上决策会读到的切片：从决策时刻起，到不早于一个复核上限的第一个切片为止。复核上限取 0.02 s，是为了让 artifact 低于 4 MiB。它作为一条记录写进 core WAL，`maximum_record_bytes` 默认 4,194,304，还剩约 7 万字节余量。代价是内核最多每 20 ms 复核一次。
  - 服务配置不再内联发布包：用 `model_release_file {path, sha256, maximum_bytes}` 引用，加载时按自己的上限读入、校验哈希，与内联写法互斥（有测试）。这样配置本身仍在默认 4 MiB 之内。上限都没有调大。
  - 如果网格再加密，artifact 会超过 WAL 单条记录上限，那时需要“WAL 里只记价值表哈希”的内核改动。这一项没有做。
- **构建时间与内存**（release 二进制，机器上另有编译并行）：`build-release` 491 s，峰值常驻 2.9 GB；`verify-release`（完整重建）491 s。网格是 5 点 edge 轴 [−4, −1.5, 1, 3.5, 6] × 5 × 2，共 15,000 个节点；时间步受 CFL 限制约 0.0155 s，时域 6 s。上一版 6 点 edge 轴、0.05 s 复核的包：844 s，峰值 4.9 GB，artifact 7.1 MB，超过 WAL 记录上限，所以没有采用。
- **市场批次率按 1/s 声明**（实测约 120/s）：只有一个隐状态，市场批次的重置是恒等、财富为 0，这个率对价值函数和决策没有影响，只影响 WAL 里审计用的逐批似然。按实测值，CFL 步长会缩到约 4 ms，求解内存会到几十 GB。
- **决策速度**：以前每次决策都要把整个模型和 artifact 重新序列化、算哈希。对这个包来说，每次几毫秒，比 20 ms 的复核间隔还长（内核还要重放一次 proposal）。现在 `Artifact::identity` 只算一次，`decide` 通过 `qvi_runtime::Versioned` 复用模型版本。回放耗时因此从 2,506 s 降到 7 s，决策结果完全相同。

### 流水线与数据

估计段为 04–05 时（决策截止 06:00:00 UTC），对照段为 06 时；切分与上一步相同。

```sh
D=~/Projects/kraken-census/l2/server-bn R=r1794542482
X="target/release/exchange-connectors --venue binance --environment live --symbol SOLUSDC --maximum-bytes 1073741824"
for k in edge mark; do   # spec-edge: QuoteEdge×2 + 风险预算；spec-mark: MarkPrice
  $X export-training --service service-SOLUSDC.json --spec spec-$k.json \
    --l2 <(gzip -dc $D/bn-20261113-04-$R.ndjson.gz $D/bn-20261113-05-$R.ndjson.gz) \
    --market <(gzip -dc $D/bnm-20261113-04-$R.ndjson.gz $D/bnm-20261113-05-$R.ndjson.gz) \
    --output dataset-$k.json --scratch scratch-$k
done
$X calibrate-edge-release --input template-input.json --dataset dataset-edge.json \
  --mark-dataset dataset-mark.json --estimate est-SOLUSDC-back.json --output build.json --report calib-report.json
$X build-release --input build.json --output release.json
$X verify-release --input release.json          # 完整重建，须得到同一个 artifact 哈希
$X paired-baseline --options paired-release.json \
  --l2 <(gzip -dc $D/bn-20261113-06-$R.ndjson.gz) --market <(gzip -dc $D/bnm-20261113-06-$R.ndjson.gz) \
  --gate gate-SOLUSDC-back.json --estimate est-SOLUSDC-back.json --release release.json --output paired.json
```

| 文件 | sha256 |
|---|---|
| dataset-edge.json（855,325 条，3 个序列，导出 42 s） | `fa3373ac5ccb87c7336d2663311c4d7141569c651d930b374445f03844b285fb` |
| dataset-mark.json（导出 51 s） | `9404079524e1774f043c2bc39475efb9328e3962323a433c132bae72c6389df3` |
| est-SOLUSDC-back.json（上一步，排在最后） | `775b2b36289f0f778840ace5fa0710242afafbab12d550cb75dafd9cbeb9fef6` |
| gate-SOLUSDC-back.json | `cdc4443e55819db7753cf4b9bc186da0ace7d7bc812dfbcccd1865bb8329a02e` |
| template-input.json | `7607570795b43dc11f7a1168c6f26c65bb278ddafdacc86cc879202034600899` |
| build.json | `99b806236d49845632024b7c0623f7c40a8486ade111e4ef0ffe4fa561c8ebfb` |
| release.json（artifact_hash `78e1a6f43fb7c86fc4a89213a8747c94058ef8da327b1b16d2e2eaed636a2ee2`） | `409aa123fa8f878fd4d9897e5ce1e27f2bda76cea8978ba01f8f0ee917346e7a` |
| 06 时 bn / bnm 解压流（配对报告 `inputs`） | `f9c5297f…` / `206c2f0e…` |

合约单位与上一步相同（tick 0.01、lot 0.01 SOL），是从录制推出来的。费率表是计划输入：maker 0，taker 4 bp，标成 `eligible: false`，不是账户实际费率。部署时必须换成账户费率表并重建，因为合约哈希会变。单位 1 张（0.01 SOL，约 0.78 USDC）可能低于 Binance 的最小名义额（本机拿不到 exchangeInfo）。所有金额按单位线性；但排队成交率是按这个单位回放的。

二进制：`build-release` 用提交 8ce58a6 的 release 构建，`verify-release` 用 e3ba757，`paired-baseline` 用 a63c980（只多了决策缓存，结果与 e3ba757 前一次 2,506 s 的运行在挂单、成交、决策次数上相同）。

### 对照段（06 时，1.00 h，60 个 60 s 块）：包的决策与配对对照

单位 1 张，maker 0，taker 4 bp（输入假设）。每笔为成交后 1/5/60 s 的净值（bp，相对成交价）。

| 做法 | 排队 | 挂单 | 成交 | 每小时（含收盘平仓） | 每笔 1 s / 60 s |
|---|---|---|---|---|---|
| 不交易 | 全部 | 0 | 0 | 0 | — |
| 固定价差 | 估计 / 队尾 | 3,772 / 3,771 | 539 | −0.0540 USDC | −1.32±0.07 / −1.14±0.27 |
| 固定价差 | 队首 | 4,902 | 2,093 | −0.0666 USDC | −0.45±0.05 / −0.41±0.07 |
| 库存敏感 | 同固定价差（库存上限 1 张，退后规则不起作用） | | | | |
| 门过滤、场景门过滤 | 全部 | 0 | 0 | 0 | — |
| **发布包（按发布的门）** | 全部 | **0** | 0 | 0 | — |
| 发布包，只计已知误差（假设） | 全部 | 0 | 0 | 0 | — |
| 发布包，零误差边际（假设） | 全部 | 0 | 0 | 0 | — |

- 包的决策：25,371 次（同一执行状态每 100 ms 至多一次，状态一变就决策）。其中 24,716 次选择“不动”。655 次（2.6%）不支持，原因都是 edge 超出值域 [−4, 6]，这时按服务的做法撤掉全部单。
- 空仓时“现在挂单 − 不动”（USDC，不计门）：
  - 买侧：5% / 50% / 95% 分位为 −4.5e-5 / −1.6e-5 / −6.1e-6，最大 −5.0e-6。
  - 卖侧：−5.6e-5 / −1.7e-5 / −7.9e-6，最大 −5.4e-6。
  - 没有一次为正。所以挂单为 0 不是哪一道门造成的：零边际时也是 0 次。按审查要求的“若门改为与不新增风险基线比较”这个假设，也仍然是 0 次。
- 发布的门：三项未知误差使 ε 未知，不新增风险。已知各项之和的两倍是 1.44e-3 USDC，约 14 个 tick·张；按它算同样是 0 次。
- 配对差（包 − 固定价差）：每小时 +0.054 USDC（队首 +0.067）。每块 95% 区间 [+0.00066, +0.00117]，取各块长中最宽的。这只说明不交易比亏着挂好，不说明包能赚钱。
- 上一步的对照（单位 100 张、约 78 USDC）：固定价差每小时 −7.7 USDC；本表按 1 张重跑，同号、量级按单位缩小。
- 上界还是下界：所有成交都是假想单回放，没有我们自己的排队位置和冲击，所以对“挂单的成交价值”是上界。即使在这个上界下，模型也判断不挂。

### 端到端（测试专用的模拟交易所）

`sim_venue_e2e_tests::e2e_sim_edge_release_posts_fills_partly_then_fully_redecides_and_cancels_unverified_live` 按顺序走完：
- 用数据流水线同一个 `release_template::program` 构建的包（2 张单位）在最优价挂单；
- 发送、确认挂着；部分成交 1/2 后重新决策；完全成交、库存到顶；
- 再决策，在另一侧挂单；标记价穿过这张单后，模型撤单，撤单确认后仍继续决策。

用的是内核自己的调用：`decide_continuous`、`take_command`、回执和成交事件，以及会话的标签函数。几行测试代码充当交易所，回应每条命令。**这不是生产链路证据**：拟合数字是合成的；三项未知误差在测试里声明为极小值；逆向选择设为有利（仅测试），否则模型不会挂单。守护进程级的 loopback 场景仍然跑不通（`driver_e2e_tests`：行情帧会清掉账户健康），本轮没有处理。`venue_double::release::posting` 现在也用同一个模板构建。旧的手写声明误差的合成包已经过不了 `validate`。

### 没做到、如实列出

- 三项误差（动作限制、信念压缩、模型结构）没有数据依据，保持未知。只要它们未知，这个包就不会挂单。
- 公开数据没有自有成交、排队结果和延迟（D2）。除成交外的自有订单转移率仍是声明的先验 2/s；成交强度和逆向选择来自假想单回放。
- 价值表没有和 WAL 解耦。artifact 必须低于单条 WAL 记录上限，网格的加密余地因此很小。
- OU 和扩散对跳动的 edge 与标记价有失配（见留出覆盖率），误差项里没有单独计入。
- 发布包里不含账户费率；`eligible: false` 的计划费率不能直接部署。
- 只做了一折切分，一个品种，一个小时的对照。

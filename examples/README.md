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

检查点保存的是内核 `State` 的完整序列化，头部记录状态结构版本（`engine::STATE_VERSION`，当前为 8）。版本 1 的检查点头部不写这个字段，所以比它更早的二进制也能读版本 1 的检查点。版本 2 起 `qvi::Decision` 多了 `advantage` 和 `epsilon_a` 两个字段，版本 3 起请求预算多了 `throttle` 和 `throttle_streak`，版本 4 起内核配置多了 `price_band_gate`、合约多了可选的 `price_band`，版本 5 起账本里的成交可以带 `fee_residual`（交易所报的费用比账务单位更细时，舍入到账务单位后的精确差额）。版本 6 起安全状态多了 `confirmed`（最近一次确认的 deadman 续期）、安全策略多了可选的 `renewal_interval_ms`。版本 7 起账本可以带 `cash_residuals`（资金费、返佣、划转等现金记录比账务单位更细时的同类精确差额）。版本 8 的结构与版本 7 相同，变的是三项应用语义：风控（亏损上限、已消耗亏损、准入财富检查）改读精确现金；行情事件不再清空账户健康，官方标记价改为按最新标记价重算保证金、亏损和安全联锁；对账不再把从未发送的已准备挂单报为缺失。同一段 WAL 按版本 7 和版本 8 重放结果可能不同，所以版本 7 的检查点也判为“不兼容”，需要时用新二进制从头重放。版本 1 到 7 的检查点对本版本是“不兼容”。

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

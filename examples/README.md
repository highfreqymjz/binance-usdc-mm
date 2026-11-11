# 示例配置说明

`kraken-service.json`、`binance-service.json` 是 demo 环境、合成规则的服务示例。`kraken-shadow.json` 是 PF_XBTUSD 真实公开行情的影子观测配置。三者都是纯公开模式：`private=false`，没有 `execution`、`model_release` 和 `control_socket`，交易能力全部关闭。所以它们不读凭据，也不可能发单。

## 纯公开影子模式怎么跑

```sh
cargo build --locked --release --workspace
mkdir -p /tmp/kraken-shadow
target/release/exchange-connectors --venue kraken --environment live --symbol PF_XBTUSD \
  serve --config examples/kraken-shadow.json --seconds 1200
```

- 命令行的 `--venue`、`--environment`、`--symbol` 必须和配置里的 `binding` 一致，否则拒绝启动。
- 不加 `--seconds` 会一直运行。要停机，在另一个终端执行 `touch /tmp/kraken-shadow/stop`。
- 再次启动前先删掉 stop 文件，然后加 `--resume`，沿用原来的两个 WAL。
- 只连接 `futures.kraken.com` 的公开 WebSocket。
- 合约单位（价格 0 位小数、数量 4 位小数、tick 1、lot 1）取自试运行时 Kraken 公开的 instruments 接口。使用前可以用 `query instruments` 核对一次。
- 输出位置：
  - 退出时，stdout 打印运行报告（records、failures、shed_records、halted 等）；
  - `/tmp/kraken-shadow/runlog/`：诊断日志，可以丢弃，恢复时不读；
  - `/tmp/kraken-shadow/alerts.jsonl`：告警，每行一个 JSON；
  - `/tmp/kraken-shadow/archive/`：已归档的 WAL 段。
- 磁盘用量（离线估算，按 1200 条/秒）：
  - core WAL 约 38 MB/分钟，evidence WAL 约 31 MB/分钟；
  - 留在原位的部分受检查点和预算约束；
  - `archive/` 会一直增长，直到每个 WAL 达到 `archive_retention.maximum_bytes`（32 GiB），之后删除最旧的段。

## 配置项

### 入口

| 配置项 | 默认 | 含义 |
|---|---|---|
| `queue_capacity` | 65536 | stream worker 可以排在服务前面的记录数。按 Kraken 突发量设定（几百毫秒内 3600+ 条）。所有槽位启动时就分配：约 9 MiB，队列满时约 25 MiB。 |
| `maximum_batch_records` | 4096 | 服务每轮最多处理的记录数，处理完再服务模型、driver 和控制口。这样深队列不会拖延 deadman 和撤单。 |
| `ping_interval_ms` / `silence_timeout_ms` | 15000 / 45000 | 客户端 ping 间隔，以及连接无任何入站帧多久判为已断开。`core.safety_policy.health_ttl_ms` 必须大于 ping 间隔。 |
| `public_overload.maximum` / `window_ms` | 3 / 300000 | 公开流过载时：丢掉积压，盘口失效，从快照重订阅。窗口内超过 `maximum` 次就停机。 |
| `public_overload.maximum_backlog_ms` | 5000 | 公开记录排队超过这个时长也算过载。有 `execution` 时改用 `execution.recovery.health_ttl_ms`。 |

### WAL

| 配置项 | 默认 | 含义 |
|---|---|---|
| `wal_group_commit` | 开，1024 条 / 5 ms | 公开行情记录按批 fsync。订单、撤单、deadman、查询之前的记录仍然立即 fsync。 |
| `core_wal_segment_bytes` / `evidence_wal_segment_bytes` | 不分段 | 按这个大小把 WAL 分段。不分段就无法归档。 |
| `core_wal_checkpoint.enabled` | 开 | 写内核状态检查点。恢复时从最新一个验证通过的检查点开始，只重放它之后的记录。 |
| `core_wal_checkpoint.every_records` / `every_bytes` | 200000 / 64 MiB | 达到任一条件就写一个检查点。 |
| `core_wal_checkpoint.retained` | 2 | 保留的检查点数。只有最旧的保留检查点已覆盖的封存段才会移入 `archive/`。 |
| `core_wal_checkpoint.maximum_bytes` | 16 MiB | 单个检查点文件的上限，超过就不写（记 `core_checkpoint_failed`，WAL 继续增长直到预算，失败安全）。检查点文件计入 `maximum_core_wal_bytes`：保留的、被隔离的，再加一个写入中的临时文件。配置校验按 `(retained + 2) × maximum_bytes` 估算。 |
| `evidence_wal_retained_segments` | 全部保留 | 除段 0 和当前段之外，原位保留的封存 evidence 段数。更旧的移入 `archive/`。 |
| `archive_retention.maximum_bytes` / `maximum_segments` | 不限 | 每个 WAL 的归档上限，超过后删除最旧的段，每次删除都写入 runlog。 |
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
| `alerts.file` | — | 告警文件，每行一个 JSON，字段有 `kind`、`reason`、`wal_seq`、`venue`、`symbol`、`initial`。`kind` 取 `halt`、`fault`、`overload`、`wal_budget`、`reconciliation`、`stop_exit`、`service_error`。启动时打不开这个文件就拒绝启动。 |
| `alerts.command` | 不执行 | 可选的本地命令，写成 argv 数组，第一个元素必须是绝对路径。不经过 shell，环境变量只保留 `PATH`，每条告警写到它的 stdin。命令失败不影响主流程。 |
| `alerts.command_timeout_ms` | 5000 | 命令超时，超时后 kill。上限 60000。 |
| `alerts.queue_capacity` | 1024 | 待写告警数，满了就丢弃并计数。 |

### 内核

| 配置项 | 默认 | 含义 |
|---|---|---|
| `core.fee_gate.enabled` / `safety_margin_millibp` | 开 / 100 | 半价差必须盖住 maker 费加安全边际，单位是 1/1000 bp。激活报价时检查，发送前再查一次。发送前不满足就撤回，不发送。 |
| `core.safety_policy.health_ttl_ms` | 示例 20000 | 只表示 feed 活性：连接在最近这段时间内证明过自己活着。它不代表行情新鲜。 |

## 配了 execution 才有的约束

这三个示例都没有 `execution`。配了 `execution` 时，启动前必须满足：

- `private=true`。
- 除非 `emergency_only`，必须有 `model_release`，而且 `model_release.maximum_market_age_ns` 不超过 3 秒。
- `execution.recovery.health_ttl_ms` 不超过 5000 ms。

否则拒绝启动。

私有流过载，或者公开流连续过载导致停机时，先按内核的紧急计划尽力撤单，再停机。撤单走 driver 已有的路径：发送前落盘、请求预算、fencing，总时长不超过一个 `timeout_ms`。没撤完的，交给交易所的 deadman。

# 统一交易所连接指南

更新：2026-11-10。本文说明当前源码的配置和使用边界；目标合同以 [最终设计](FINAL_SYSTEM_DESIGN.md) 第2、15–17节为准，当前缺口见 [实施状态](IMPLEMENTATION_STATUS.md)，实现由 [任务管理](AGENT_COORDINATION.md) 统筹。两个具体 venue 的代码已经存在，可扩展公共 adapter 合同尚待 #52 完成，不能把 `Venue::{Kraken,Binance}` 二选一视为第三家交易所已经可插拔。

## 当前入口和环境

唯一应用入口是 `exchange-connectors`。`query`、`capture` 是诊断工具，`replay`、`model` 是离线工具，`serve` 是长期服务，`control` 是本地管理入口，`watchdog` 是独立应急接管入口。所有命令显式绑定 venue、environment、symbol，默认环境 `demo`；不因不可达自动改用 live。

```sh
cargo build --locked --workspace
cargo run -p exchange-connectors -- --venue kraken --environment live --symbol PF_XBTUSD query instruments
cargo run -p exchange-connectors -- --venue binance --environment live --symbol BTCUSDC query instruments
cargo run -p exchange-connectors -- --venue kraken --environment live --symbol PF_XBTUSD capture --seconds 5 --output /tmp/kraken-book.ndjson
cargo run -p exchange-connectors -- --venue kraken --symbol PF_XBTUSD replay --input examples/kraken-connection.ndjson --binding examples/kraken-connection.json --output /tmp/kraken-facts.ndjson
cargo run -p exchange-connectors -- --venue binance --symbol BTCUSDC replay --input examples/binance-connection.ndjson --binding examples/binance-connection.json --output /tmp/binance-facts.ndjson
```

输出文件必须不存在。`--timeout-ms`、`--maximum-bytes` 约束诊断请求；`capture` 的 `--reconnects` 限制重连次数。离线绑定和示例均为合成规则，不代表真实账户网格、费率、保证金或权限。诊断工具不等于生产预算调度器，不能在交易运行时额外消耗同一账户/IP 的独占额度。

当前 Kraken adapter 限定支持的 PF 线性永续，Binance adapter 限定 USDC 永续；产品必须经规则及账户能力核验。新增交易所/产品的流程按最终设计2.3，不只换 hostname 或 symbol。

## 公共和私有证据

Kraken 公共盘口使用其原生快照/序列；Binance 开 WS 后获取 REST 快照并按适用协议桥接与校验。缺口失效并重建，不把 ticker/mark 当完整 L2。采集保留 venue/environment/symbol、连接 epoch、接收时钟、raw JSON 和 payload；回放核对 raw/payload 和 hash。不同进程的本地接收时钟不能直接拼接。

`replay --wal PATH` 可将公共事实交给共享 core WAL，检查身份和来源游标，不制造账户健康或交易许可。输出权限0600，读取逐条有字节上限。

私有连接从环境读取 `KRAKEN_API_KEY` / `KRAKEN_API_SECRET` 或 `BINANCE_API_KEY` / `BINANCE_API_SECRET`。Kraken Derivatives 交易/私有流使用 Futures 凭据；费用资格可能涉及独立官方查询能力，不把 Spot key 当作 Futures 交易凭据，也不在当前命令中假定已支持额外费用接口。密钥不写入参数、配置、Git、归档或错误消息。

```sh
cargo run -p exchange-connectors -- --venue kraken --environment live --symbol PF_XBTUSD query account
cargo run -p exchange-connectors -- --venue kraken --environment live --symbol PF_XBTUSD query positions
cargo run -p exchange-connectors -- --venue kraken --environment live --symbol PF_XBTUSD query open-orders
cargo run -p exchange-connectors -- --venue kraken --environment live --symbol PF_XBTUSD query fills
cargo run -p exchange-connectors -- --venue kraken --environment live --symbol PF_XBTUSD capture --private --seconds 60 --output /tmp/kraken-private.ndjson
```

Binance 对应命令替换 venue/symbol；`query order --client-id ID` 查询单一订单。单次 fills 不是完整历史，HTTP 成功不是订单已生效的证据。Kraken challenge 私有订阅和 Binance listenKey 生命周期各自实现；鉴权回显不归档。历史与私有流的重叠、稳定成交 ID、迟到费用和完整性证明仍须独立验收。

## 长期服务配置

`daemon::ConfigFile` 位于 `crates/exchange-connectors/src/daemon.rs`，拒绝未知配置字段。字段如下，结构类型以源码为准，不将目标接口名称当成已实现 API。

| 字段 | 当前含义和约束 |
|---|---|
| `binding` / `core` | 环境、部署及市场规则身份一致；core 含风险委托、状态容量、预算/成本和保护策略 |
| `core_wal` / `evidence_wal` | 不同路径；共享事实事务与原始证据分别持久化，启动/恢复核对绑定 |
| `stop_file` | 启动前不得存在；出现后结束服务并失效健康，当前不能据此宣称撤单和平仓已完成 |
| `queue_capacity` / `maximum_record_bytes` | 有界队列和记录字节上限，不能用无界缓冲绕过过载 |
| `timeout_ms` / `reconnects` | 网络时间界和重连限制 |
| `private` | 是否启用私有 worker；公共示例为 false |
| `control_socket` | 可选本地 owner socket，权限0600；已有路径不会被启动代码直接删除 |
| `execution` | 可选 driver；普通执行要求 private 和 control socket；应急模式允许无控制 socket |

```sh
cargo run -p exchange-connectors -- --venue kraken --symbol PF_XBTUSD serve --config examples/kraken-service.json
# 另一终端请求结束证据服务：
touch /tmp/kraken-service.stop
# 停止后确认状态，移除 stop 文件；用原始配置和两份原始 WAL 加 --resume 恢复。
```

两个 checked-in service 示例均为合成公共观测配置：不启用 private、execution 或 control socket，不作为可交易配置。`--seconds N` 仅限制 smoke 时长。服务有单写者和有界 worker，raw 先持久化再应用，重连及重启保持恢复锁。当前调度饥饿、同步恢复 I/O 和 receive/apply 时间混用由 #54 修复，不能宣称这些目标已经达成。

## 执行、预算和恢复

`driver::Config` 当前必需字段：`authority`、`owner`、`clock_epoch`、`lease_ms`、`maximum_admission_ms`、`server_uncertainty_ms`、`bootstrap`、`recovery`；`emergency_only` 默认 false。

- `bootstrap`：`exclusive_scopes`、`transport_drain_ms`。声明全部预算作用域的真实独占；按可能窗口满额占用，等待排空和补充时界后建立新基线，不是假造已观测零计数。不满足独占不能直接开启此模式。
- `recovery`：`inception_ms`、`retained_since_ms`、`maximum_pages`、`refresh_ms`、`health_ttl_ms`、`maximum_cycle_ms`。起点必须在可保留区间内，刷新/新鲜度/页数/周期有界。当前代码阶段包括合约、前后账户/仓位、订单/成交/现金历史和 mark；缺少独立活动订单阶段等完整性缺口仍由 #53/#54 处理。
- 时间：fencing 使用本机共享单调时钟及部署 epoch；`server_uncertainty_ms` 是配置声明，代码不会自动证明服务器时间误差。必须在发布前提供实测/校准依据。
- 请求成本：每个 REST、WS 连接/消息、快照、私有续期和 deadman 均须在共享成本模型覆盖，按真实 IP/账户/连接作用域保留保护额度。生产成本清单和 quiet bootstrap 故障验收尚待完成。

`execution::Binding` 绑定账户、产品、单位/乘数、规则、能力和部署；`prepare` 只编码被支持动作。`execution::dispatch` 是订单发送门，`service`/`broker` 为查询与连接服务请求共用准入。风险、期限、WAL、fencing 和请求占用必须都有效才发送；网络不明保留 UNKNOWN，不按目标重发。当前 HTTP 响应分类、历史查询和能力映射仍须双所 conformance 测试，不能称为全部官方 API 已完成。

## 管理和独立应急

在已启用 socket 的配置中读取状态：

```sh
cargo run -p exchange-connectors -- --venue kraken --symbol PF_XBTUSD control --socket /tmp/kraken-service.sock
```

`control::Request` 当前支持 status、frame、event、order_evidence；typed 请求仍需经过内核检查。当前实现接受部分模型/账户事件不代表首版生产允许在线训练、自动模型替换或手工制造交易许可；目标权限收敛由 #54/#57 验收。没有 checked-in `control-request.json` 示例，不引用不存在的文件。

`watchdog` 当前实现等待 primary 租约失效，取得新 fencing term，复制受限数量 source WAL 到独立 emergency WAL，以 emergency-only driver 继续恢复和撤单/减仓。它需要已审核的 private/execution 配置及独立存储；公共 service 示例缺少这些必需条件，不能用于启动 watchdog。用 `watchdog --help` 查看路径和记录上限参数，真实部署配置、残仓/unclean 结果及独立进程故障演练由 #54/#58 交付。

### watchdog 必需条件（生产前核对）

- `execution` 字段已填写，且 `execution.emergency_only = true`；
- `execution.owner` 会被 watchdog 自动追加 `/watchdog` 后缀；
- `emergency_wal` 与 `emergency_evidence` 必须与主 `core_wal` / `evidence_wal` 路径不同，且互不相同；
- `control_socket` 在应急配置中为 `None`（应急不接管控制 socket，只走独立 emergency WAL）；
- `maximum_source_records > 0`，为受限数量的 source WAL 复制上限；
- `--seconds` 可限制 watchdog 运行时长，超时未接管则返回 `took_over: false`；
- 应急 driver 只能 Cancel / Reduce，**不能 Post / Amend**；独立进程故障演练须在独立 worktree 中完成并记录。

## 验证和来源

历史只读证据：Kraken live instruments 返回200，约5秒公开采集有1个快照、3924个连续增量、0个无效盘口；另有服务启动/恢复 smoke。Kraken demo 曾返回301，Binance demo 曾返回451。这些是当次环境结果，不是持续可用保证。未记录真实私有执行验收，不能将历史公开连通升级为已完成双所实盘。

源码/测试存在与官方协议核验是两项证据。每个 adapter 交付 endpoint/cost/capability manifest、核验日期、官方 URL 和 fixture，详见最终设计15.4及任务 #53。

- [Kraken Futures REST](https://docs.kraken.com/exchange/guides/futures/rest)
- [Kraken Derivatives 限流](https://docs.kraken.com/exchange/guides/futures/ratelimits)
- [Kraken Futures WS](https://docs.kraken.com/exchange/guides/futures/websockets)
- [Kraken 已弃用费用接口说明](https://docs.kraken.com/api-reference/fee-schedules/get-fee-schedules)
- [Binance USDⓈ-M General Info](https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/general-info)

官方链接是实施依据，不代表当前仓库已经逐端点通过验收。

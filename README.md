# Kraken / Binance 统一做市工作区

一个统一、可扩展的交易所连接与做市核心。默认应用入口是 `exchange-connectors`。目标是一份可扩展的交易所契约，先由 Kraken 永续和 Binance USDC 永续适配器实现。两者共享 `mm-core` 的模型、风险、账务和持久化执行内核。交易所特定代码已存在；可扩展适配器契约与完整的生产集成仍是未完成工作，不属于已接受的能力。

完整的系统架构图见 [系统架构图](docs/architecture.mmd)，涵盖每个 crate、模块、适配器和数据路径。

## 1. 目的与边界

系统面向各交易所之间的一个共享核心契约：

- **一个执行内核**（`mm-core`）：基于 WAL 的单写者状态、订单有限状态机、账本、风险、围栏、请求预算、恢复。
- **一条观测/模型路径**：规范化事实 → 观测桥 → 联合模型 → 有界 QVI/SMDP 决策 → Proposal。
- **可扩展的交易所适配器**（`adapter.rs` / `registry.rs`）：内置 Kraken 和 Binance，第三个合成适配器用于一致性与故障注入测试。核心不导入任何交易所协议、认证或端点代码；交易所差异通过显式、版本化的规则/能力提供。
- **仅离线进行模型工作**：拟合、编译、求解在离线任务中运行；实时服务加载固定的、版本化的模型发布，不在线训练。

生产边界（来自 `FINAL_SYSTEM_DESIGN.md` §1.1）：实时程序保留行情重建、私有成交、账户状态、订单发送/撤销、deadman、恢复和账务。模型拟合、结构选择、回测、消融和前测评分在离线工具中完成。无在线训练，无自动模型替换，无第二套策略。

真实资金执行和经济验收需要明确的账户与预算授权；离线检查通过不等于实时交易认证。见 §16 Q0–Q4 和 `docs/EXECUTION_SAFETY_ACCEPTANCE.md`。

## 2. 快速开始

```sh
# 构建整个工作区（锁定依赖，离线）
cargo build --locked --workspace

# 对 Kraken 永续进行公开发现（默认 demo 环境）
cargo run -- --venue kraken --environment live --symbol PF_XBTUSD query instruments

# 采集 5 秒公开盘口证据
cargo run -- --venue kraken --environment live --symbol PF_XBTUSD capture --seconds 5 --output /tmp/kraken-book.ndjson

# 将采集的证据离线回放为规范化事实
cargo run -- --venue kraken --symbol PF_XBTUSD replay \
  --input examples/kraken-connection.ndjson \
  --binding examples/kraken-connection.json \
  --output /tmp/kraken-facts.ndjson

# 运行长期单写者证据服务
cargo run -- --venue kraken --symbol PF_XBTUSD serve --config examples/kraken-service.json
# 另一终端：touch /tmp/kraken-service.stop
```

示例使用合成规则并禁用所有交易能力。其默认环境为 `demo`。不要只改主机名就用合成账户规则进行交易。公开模式不加载凭证；私有模式使用 `KRAKEN_API_KEY` / `KRAKEN_API_SECRET` 或对应的 `BINANCE_` 变量。

## 3. CLI 命令

| 命令 | 用途 |
|---|---|
| `query` | 公开发现或认证读取（交易品种、盘口、标记价格、账户、持仓、未平仓订单、成交、订单） |
| `capture` | 有界的公开/私有 WebSocket 证据采集 |
| `serve` | 长期单写者证据服务（WAL、检查点、组提交、过载、时钟跳变） |
| `control` | 本地控制套接字上的类型化所有者请求（状态、帧、事件、订单证据） |
| `model` | 离线模型任务（通过 mm-core `Job` 进行拟合/编译/求解） |
| `replay` | 将证据离线回放为规范化事实，可选写入核心 WAL |
| `watchdog` | 独立的紧急接管，写入独立的紧急 WAL |
| `wal-verify` / `wal-checkpoint` | 离线 WAL 哈希链验证与检查点写入 |
| `evidence-report` | 证据 WAL 的离线数据质量报告 |
| `wal-bench` | 服务日志路径下的 WAL 写入基准测试 |

所有命令都显式绑定 `--venue`、`--environment` 和 `--symbol`；默认环境为 `demo`。不可达的交易所不会被静默切换到实时。

## 4. 工作区布局

| crate | 职责 |
|---|---|
| `crates/exchange-connectors` | 生产连接应用、交易所适配器、单写者证据服务、守护进程、驱动、执行、会话、流、代理、恢复、看门狗、控制 |
| `crates/mm-core` | 共享内核：引擎、WAL/日志、账本、订单、合约、风险、安全、围栏、请求预算、健康、联合模型（QVI/SMDP/Hawkes/过滤） |
| `crates/trading-types` | 精确整数原子、单位（tick/lot/小数位）、中立规则、`PriceBand`、`LimitRules` |
| `crates/binance-protocol` | Binance 适配器使用的 Binance 线解码 |
<<<<<<< HEAD
| `crates/mm-sim` | 合成市场模拟与故障注入工具（仅用于测试）。**不下自己的单、基线为伪造（固定为 QVI 均值的 0.5/0.7 倍），不可作为任何验收证据。** 回放上的配对基线见 `exchange-connectors paired-baseline`。 |

旧的 `binance-mm` / `joint-model` 可执行入口和重复的 main 工作树已移除。剩余的回归测试位于 `crates/exchange-connectors/tests/` 和 `crates/mm-core/tests/`。

## 5. 架构概览

完整图表（含每个模块、数据路径、控制面和工具）见 `docs/architecture.mmd`：

```
外部交易所（Kraken 永续 / Binance USDC-M）
          │ TLS / DNS / 事件驱动 I/O (mio::Poll)
          ▼
┌─────────────────────────────────────────────┐
│  exchange-connectors（默认二进制）          │
│  ┌─────────┐  ┌─────────────────────────┐   │
│  │   CLI   │  │   守护进程服务          │   │
│  │ query/  │  │  ConfigFile, WAL,       │   │
│  │ capture │  │  检查点, 过载, 时钟跳变 │   │
│  │ serve…  │  │  stop-file              │   │
│  └────┬────┘  └───────────┬─────────────┘   │
│       │                   │                 │
│  会话 ◄──── 适配器注册表 ◄─ 适配器          │
│  (原子    │   Kraken / Binance / 合成  │   │
│   入口)   │   ExecutionAdapter 特征     │   │
│       │                   │                 │
│  驱动 ◄─ 执行 ◄─ 代理/服务 ◄─┐ │
│  (调度)   (发送门)      (预算)  │ │
│       │                   │               │ │
│  市场适配器 ◄─ 观测桥 ◄───────┘ │
│  (规范化盘口)  (规范化 → Delivered) │ │
│       │                   │                 │ │
│  mm-core 共享内核（与交易所无关）          │ │
│  引擎 · 日志 · 账本 · 订单 · 风险           │ │
│  安全 · 围栏 · 请求预算 · 联合模型           │ │
│  (Hawkes · 过滤 · QVI · SMDP)             │ │
└─────────────────────────────────────────────┘
```

## 6. 关键设计契约

这些来自 `docs/FINAL_SYSTEM_DESIGN.md`，按 `docs/IMPLEMENTATION_STATUS.md` 中的进度逐步实现：

- **Q0 — 目标与事实契约**：状态/单位、奖励、风险、边界、能力/数据字典、来源与缺口。
- **Q1 — 联合过程与观测**：QR-Hawkes 观测规模模型、共同标记/队列、延迟、观测与推断。
- **Q2 — 控制与数值**：离线有界 Bellman/延续值构建，在线有限候选比较，单一 Proposal。
- **Q3 — 真实执行校准**：公开 + 自身生命周期证据，冻结的发布包与受限配置。
- **Q4 — 经济与容量**：连续账户报告、基线/消融、规模与故障评估。

六项 P0/P1 验收契约（设计 §16）：可观测信念状态、动作依赖生成器、决策可识别性、价值保持压缩、标记–盘口–执行/路径风险、操作者/策略证书。

执行安全验收（设计 §13、§15–16，`docs/EXECUTION_SAFETY_ACCEPTANCE.md`）：公开市场、观测/时间、私有/账务、命令状态、双交易所协议、请求预算、发送门、恢复、调度、deadman、风险/模型、WAL/磁盘、独立看门狗、停机/退出、发布/运维。

## 7. 配置

`daemon::ConfigFile`（位于 `crates/exchange-connectors/src/daemon.rs`）拒绝未知字段。主要部分：

- `binding` / `core`：交易所、环境、部署、市场规则身份；core 包含风险委托、状态容量、预算/成本、保护策略。
- `core_wal` / `evidence_wal`：不同路径；共享事实事务与原始证据分别持久化；启动/恢复时验证绑定。
- `stop_file`：启动时不得存在；出现后结束服务并使健康失效。
- `queue_capacity` / `maximum_record_bytes`：有界队列和记录字节；无无界缓冲。
- `private`：是否启用私有工作器（公开示例为 `false`）。
- `execution`：可选驱动；正常执行需要 `private` 和控制套接字；紧急模式允许无控制套接字。
- `control_socket`：可选本地所有者套接字（模式 0600）。
- `fee_schedule`：版本化，绑定产品/账户，带来源、生效/过期和 maker/taker 费率。过期的费率表阻止新增风险；撤单和安全退出仍可用。
- `price_band_gate`：Binance `PERCENT_PRICE` 围绕官方标记价格的带宽检查。
- `requests`：共享 IP/账户/连接预算维度，命令成本（下单/撤单/修改/减仓/查询/deadman），限流。

两个检入的服务配置是公开模式：`examples/kraken-service.json` 和 `examples/binance-service.json`（`private: false`，所有能力 `false`，不可交易）。`stop_file` 和 WAL 路径按交易所分开，绑定到 `contract.identity`。

## 8. 构建、测试与静态检查

```sh
cargo build --locked --workspace
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo doc -D warnings
cargo build --locked --release --workspace
cargo audit                    # 零漏洞
scripts/smoke.sh target/debug/exchange-connectors   # CLI 冒烟测试
```

工程门（在 `main` 上当前全部绿色）：fmt、带 `-D warnings` 的全部目标 clippy、工作区测试、发布构建、CLI 冒烟、`cargo doc -D warnings`、`cargo audit` 零漏洞。声明 MSRV 1.94（在 CI 中验证，不一定在本地验证）。

真实交易所和真实账户验收与工程绿灯分离，需要明确授权。Kraken demo 过去曾返回 HTTP 301，Binance demo 曾返回 HTTP 451，均未绕过。只读 Kraken 公开冒烟返回 HTTP 200。

## 9. 文档

| 文档 | 用途 |
|---|---|
| `docs/FINAL_SYSTEM_DESIGN.md` | 目标架构、数学、风险、经济、交付契约（§1–19） |
| `docs/IMPLEMENTATION_STATUS.md` | 当前状态、缺口、阶段进度、证据等级 |
| `docs/AGENT_COORDINATION.md` | 任务归属、依赖、合并门 |
| `docs/COLLABORATION.md` | 协作与验收流程 |
| `docs/EXCHANGE_CONNECTIONS.md` | 配置与 CLI 使用边界 |
| `docs/EXECUTION_SAFETY_ACCEPTANCE.md` | 执行与恢复的故障矩阵验收 |
| `docs/architecture.mmd` | 完整系统架构图（本文档的图示） |
| `docs/VALIDATION_LOG.md` | 有日期的历史验证记录 |
| `docs/DESIGN_REVIEW_20261110.md` | 历史设计评审 |
| `docs/DOCUMENTATION_AUDIT.md` | 文档审计范围 |

## 10. 安全声明

这是一个正在进行的工作。共享内核、适配器和服务作为源码接线存在；完整的生产链路（私有执行、完整恢复、真实账户经济、真实交易所验收）仍未完成。不要把离线测试通过、文件存在或 mock 当作生产链路完成证据。真实资金交易需要明确的账户授权、已验证的费率表、已证明的安全退出能力，并按 `COLLABORATION.md` 和 `AGENT_COORDINATION.md` 进行独立评审。

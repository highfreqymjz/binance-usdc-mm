# Binance USDC 永续做市系统

生产目标：Binance USDⓈ-M、单个 USDC 永续交易对，一个做市主进程；无人值守真实资金还需要独立 watchdog。唯一规范是[最终设计](docs/FINAL_SYSTEM_DESIGN.md)。

## 结构

两个 crate、两种运行模式：

| crate | 职责 |
|---|---|
| `crates/mm-core` | 唯一事实内核：精确单位与账务、订单簿、QR-Hawkes、联合信念、QVI、订单 FSM、风控、WAL、恢复、模型准入 |
| `crates/exchange-connectors` | Binance 协议/连接/REST/私有流、Session、调度、持久发送门、恢复、watchdog、服务与部署工具 |

| 模式 | 命令 | 说明 |
|---|---|---|
| Shadow Run | `exchange-connectors ... shadow --config C` | 公开行情、硬性不发送。有 `model_release_file` 时记录 no-send QVI 候选；没有时只读采集并报告 `ModelUnavailable` |
| Real Run | `exchange-connectors ... real --config C`（别名 `serve`） | 私有流、账户和执行；需要用户单独授权账户、资金、风险委托和退出方案 |

离线工具 `exchange-offline`（`--features offline-tools` 构建，不含发送入口）：`export-training`、`calibrate-release`、`build-release`、`verify-release`，以及 `evidence-report`、`wal-verify`、`wal-checkpoint`、`wal-bench`。它们是 Shadow 预热时的显式模型发布步骤，不在 Real 热路径运行，不自动训练或换版。

没有回测、虚拟交易所、模拟成交、Paper PnL 或历史策略回放；Shadow 候选不是成交或盈利证据。当前缺口见[实施状态](docs/IMPLEMENTATION_STATUS.md)。

## 公开只读入口

```sh
cargo run -p exchange-connectors -- --venue binance --environment live --symbol BTCUSDC query instruments
cargo run -p exchange-connectors -- --venue binance --environment live --symbol BTCUSDC shadow --config <config.json>
```

BTCUSDC 是示例，不是最终选币结果。配置由 `deploy/bin/mm-mkconfig.py` 从 Binance 实际 exchangeInfo 生成。公开工具不需要账户凭据。

## 文档

- [最终设计](docs/FINAL_SYSTEM_DESIGN.md)：目标行为、模型和交付条件。
- [实施状态](docs/IMPLEMENTATION_STATUS.md)：已有能力与阻断项。
- [运行手册](docs/OPERATIONS.md)：配置、启停、恢复和离线工具。
- [部署](deploy/README.md)：服务器上的 Shadow Run 安装与启动。
- [配置示例](examples/README.md)、[首次连接清单](examples/BINANCE_FIRST_CONNECT_CHECKLIST.md)。
- [协作要求](AGENTS.md)。

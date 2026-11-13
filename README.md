# Binance USDC 永续做市系统

生产目标：Binance USDⓈ-M、单个 USDC 永续交易对，一个做市主进程；无人值守真实资金还需要独立 watchdog。唯一规范是 [最终设计](docs/FINAL_SYSTEM_DESIGN.md)。Kraken 仅保留离线适配合同和公开参考行情用途。

## 当前边界

生产路径：原生消息 → canonical 事实 → 观测与联合后验 → 固定继续价值下的有限动作比较 → Proposal → 风控、WAL、预算和 fencing → 执行 → 账户账务。

已存在共享内核、两所协议实现、观测反应器、发布工具、恢复和保护路径。当前尚未完成全部工程、Binance 实网和经济验收；具体缺口只维护在 [实施状态](docs/IMPLEMENTATION_STATUS.md)。不将提交标题、合成示例或历史 CI 结果视为当前系统完成证据。

## 工作区

| 目录 | 保留职责 |
|---|---|
| `crates/exchange-connectors` | 主程序、协议适配、Session、调度、持久发送门、恢复和 watchdog |
| `crates/mm-core` | 唯一事实内核、精确账务、订单状态机、风控、WAL、联合模型和 QVI |
| `crates/trading-types` | 精确单位与中立规则 |
| `crates/binance-protocol` | Binance 消息解码 |
| `crates/mm-sim` | 离线撮合、基线和参考策略模拟；尚未评价生产决策器 |
| `tools/market-census` | 公开行情录制、质量检查和离线研究 |
| `deploy` | Binance 公开只读采集部署；实盘服务完整交付仍待完成 |
| `examples` | 明确标注的合成配置与离线样例，不代表账户规则 |

生产不运行训练、全域求解或策略晋级作业。`core-model`、`core-kernel`、`account-economics` 和 `mm-sim` 是离线工具，不是并行实盘策略入口。

## 公开只读入口

```sh
cargo run -p exchange-connectors -- --venue binance --environment live --symbol BTCUSDC query instruments
cargo run -p exchange-connectors -- --venue binance --symbol BTCUSDC serve --config examples/binance-service.json
```

BTCUSDC 是示例，不是最终选币结果。服务示例使用合成规则、交易能力关闭，不能改一个开关直接实盘。公开工具不需要账户凭据。

## 文档

| 文档 | 唯一职责 |
|---|---|
| [最终设计](docs/FINAL_SYSTEM_DESIGN.md) | 目标行为、数学与交付合同 |
| [实施状态](docs/IMPLEMENTATION_STATUS.md) | 当前源码能力和缺口 |
| [任务协调](docs/AGENT_COORDINATION.md) | 待办、依赖与 GitHub 状态 |
| [协作流程](docs/COLLABORATION.md) | 文件归属和审核规则 |
| [连接指南](docs/EXCHANGE_CONNECTIONS.md) | 当前 CLI 和配置 |
| [运行手册](docs/OPERATIONS.md) | 启动、保护、恢复与升级 |
| [执行安全清单](docs/EXECUTION_SAFETY_ACCEPTANCE.md) | 需要验证的故障合同 |
| [验证记录](docs/VALIDATION_LOG.md) | 有明确基准的检查记录 |
| [架构图](docs/architecture.mmd) | 当前路径和离线边界 |

历史评审、旧任务映射、旧调查和集成报告已从活动目录移除；需要溯源时使用 Git 历史。旧证据 schema 和 checkpoint 拒绝测试保留，用于避免错误读取历史账务数据。

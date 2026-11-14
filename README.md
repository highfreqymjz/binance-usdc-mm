# Binance USDC 永续做市系统

生产目标：Binance USDⓈ-M、单个 USDC 永续交易对，一个做市主进程；无人值守真实资金还需要独立 watchdog。唯一规范是 [最终设计](docs/FINAL_SYSTEM_DESIGN.md)。

## 当前边界

目标生产路径：币安 adapter 将原生消息转换为 canonical 事实 → 观测与联合后验 → 固定继续价值下的有限动作比较 → Proposal → 风控、WAL、预算和 fencing → 执行 → 账户账务。

已存在共享内核、币安协议实现、观测反应器、发布工具、恢复和保护路径，以及录制上的闭环回放（`sim-replay`）。目前没有盈利证据：maker 费 0 下测过的 6 个 USDC 永续被动做市均为负；真实账户从未连接。具体结论与缺口只维护在 [实施状态](docs/IMPLEMENTATION_STATUS.md)。不将提交标题、合成示例或历史 CI 结果视为当前系统完成证据。

模型诊断只读消费实时、录制或模拟事件，比较预测与随后可见的结果。录制闭环回放由 `exchange-connectors sim-replay` 完成：录制经生产 Session 与内核驱动发布包，命令由模拟撮合执行；生成式订单流的模拟在 `mm-sim`。

## 当前工作区

| 目录 | 保留职责 |
|---|---|
| `crates/exchange-connectors` | 主程序、协议适配、Session、调度、持久发送门、恢复和 watchdog |
| `crates/mm-core` | 唯一事实内核、精确账务、订单状态机、风控、WAL、联合模型和 QVI |
| `crates/trading-types` | 精确单位与中立规则 |
| `crates/binance-protocol` | Binance 消息解码 |
| `crates/mm-sim` | 离线撮合、基线和参考策略的生成式模拟；生产决策器在录制上的闭环见 `sim-replay` |
| `tools/market-census` | 公开行情录制、质量检查和离线研究 |
| `deploy` | Binance 公开录制影子、公开决策影子和无下单能力的私有只读实例；实盘服务与 watchdog 的完整交付仍待完成 |
| `examples` | 明确标注的合成配置与离线样例，不代表账户规则 |

生产不运行训练、全域求解或策略晋级作业。`account-economics` 和 `mm-sim` 是离线工具，不是并行实盘策略入口。

## 公开只读入口

```sh
cargo run -p exchange-connectors -- --venue binance --environment live --symbol BTCUSDC query instruments
cargo run -p exchange-connectors -- --venue binance --symbol BTCUSDC serve --config examples/binance-service.json
```

BTCUSDC 是示例，不是最终选币结果。服务示例使用合成规则、交易能力关闭，不能改一个开关直接实盘。公开工具不需要账户凭据。

## 使用入口

- [最终设计](docs/FINAL_SYSTEM_DESIGN.md)规定目标行为、模型和交付条件。[实施状态](docs/IMPLEMENTATION_STATUS.md)列出当前已有能力及阻断项。
- [运行手册](docs/OPERATIONS.md)包含连接命令、配置、离线工具（`sim-replay`、`account-check`、`compare-queue-bounds`、`estimate-action-restriction` 等）、启停恢复和执行故障验收矩阵。[配置示例](examples/README.md)、[首次连接清单](examples/BINANCE_FIRST_CONNECT_CHECKLIST.md)和[部署说明](deploy/README.md)（含私有只读的负责人步骤）随部署工具分发。
- [行情录制](tools/market-census/README.md)和[离线模拟](crates/mm-sim/README.md)说明各自工具的实际输入输出。
- 任务认领、提交和审核规则见[协作要求](AGENTS.md)。

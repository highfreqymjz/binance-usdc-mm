# Binance USDC 永续做市系统

生产目标：Binance USDⓈ-M、单个 USDC 永续交易对，一个做市主进程；无人值守真实资金还需要独立 watchdog。唯一规范是 [最终设计](docs/FINAL_SYSTEM_DESIGN.md)。

## 当前边界

目标生产路径：币安 adapter 将原生消息转换为 canonical 事实 → 观测与联合后验 → 固定继续价值下的有限动作比较 → Proposal → 风控、WAL、预算和 fencing → 执行 → 账户账务。

已存在共享内核、币安协议实现、观测反应器、发布工具、恢复和保护路径。当前尚未完成全部工程、Binance 实网和经济验收；具体缺口只维护在 [实施状态](docs/IMPLEMENTATION_STATUS.md)。不将提交标题、合成示例或历史 CI 结果视为当前系统完成证据。

模型诊断只读消费实时、录制或模拟事件，比较预测与随后可见的结果。录制行情和生成行情都经 Binance decoder、Session、Engine、持久准入及 canonical 私有回报接入同一生产策略；虚拟执行与生成市场的假设、缺失证据见实施状态。

## 当前工作区

| 目录 | 保留职责 |
|---|---|
| `crates/exchange-connectors` | 主程序、协议适配、Session、调度、持久发送门、恢复和 watchdog |
| `crates/mm-core` | 唯一事实内核、精确账务、订单状态机、风控、WAL、联合模型和 QVI |
| `crates/mm-sim` | 生成市场真值、内部 L3 撮合与精确模拟账务；录制回放的虚拟延迟、队列估计与执行账户也由此 crate 拥有 |
| `tools/market-census` | 公开行情录制、质量检查和离线研究 |
| `deploy` | Binance 公开只读采集部署；实盘服务完整交付仍待完成 |
| `examples` | 明确标注的合成配置与离线样例，不代表账户规则 |

生产不运行训练、全域求解或策略晋级作业。`core-model`、`core-kernel`、`account-economics` 和 `mm-sim` 是离线工具，不是并行实盘策略入口。

主程序 `calibrate-release` 是唯一拟合编排入口：`--plan` 接受通用 `Plan`，或接受 quote-edge `TemplateInput`；后者还要求同录制的 `--mark-dataset` 与 `--adverse-selection`。两类拟合保留各自必要的计算，但统一经 `release_calibration` 入口产出 `ReleaseBuild` 和对应报告。正式模型发布只走 `build-release`，输入为该 `ReleaseBuild`，输出为带完整身份、支持域和误差来源的 `ModelRelease`；`verify-release` 校验并可完整重建。`core-model job` 只处理评分、验证、经济诊断和明确标记的参考求解；`compile-diagnostic` 仅供非发布诊断。`Program::compile()` 不能作为生产制品来源。

## 公开只读入口

```sh
cargo run -p exchange-connectors -- --venue binance --environment live --symbol BTCUSDC query instruments
cargo run -p exchange-connectors -- --venue binance --symbol BTCUSDC serve --config examples/binance-service.json
```

BTCUSDC 是示例，不是最终选币结果。服务示例使用合成规则、交易能力关闭，不能改一个开关直接实盘。公开工具不需要账户凭据。

## 使用入口

- [最终设计](docs/FINAL_SYSTEM_DESIGN.md)规定目标行为、模型和交付条件。[实施状态](docs/IMPLEMENTATION_STATUS.md)列出当前已有能力及阻断项。
- [运行手册](docs/OPERATIONS.md)包含连接命令、配置、启停恢复和执行故障验收矩阵。[配置示例](examples/README.md)、[首次连接清单](examples/BINANCE_FIRST_CONNECT_CHECKLIST.md)和[公开采集部署](deploy/README.md)随部署工具分发。
- [行情录制](tools/market-census/README.md)和[离线模拟](crates/mm-sim/README.md)说明各自工具的实际输入输出。
- 任务认领、提交和审核规则见[协作要求](AGENTS.md)。

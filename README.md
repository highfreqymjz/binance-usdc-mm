# Binance USDC 永续做市系统

生产目标：Binance USDⓈ-M、单个 USDC 永续交易对，一个做市主进程；无人值守真实资金还需要独立 watchdog。唯一规范是 [最终设计](docs/FINAL_SYSTEM_DESIGN.md)。

## 当前边界

目标生产路径：币安 adapter 将原生消息转换为 canonical 事实 → 观测与联合后验 → 固定继续价值下的有限动作比较 → Proposal → 风控、WAL、预算和 fencing → 执行 → 账户账务。

已存在共享内核、币安协议实现、观测反应器、发布工具、恢复和保护路径。服务器脚本 `mm-shadow-run` 仍以 `serve` 运行公开 Recorder，不加载模型，也不是 Decision Shadow。独立 `exchange-connectors shadow` 命令要求有效的哈希校验 ModelRelease，硬性禁止私有流、执行配置及控制 socket，并在同一 Core 上记录不发送的 QVI 候选；它不会生成订单状态。标准完整联合模型发布包、真实服务器连续运行和因果延迟/支持域验收尚未完成；不能把候选日志记作真实成交或盈利证据。完整订单生命周期 Replay、Binance 实网和经济验收也未完成；具体缺口只维护在 [实施状态](docs/IMPLEMENTATION_STATUS.md)。live `exchange-connectors`、feature-gated `exchange-offline` 和 opt-in `mm-sim-replay` 的边界见[运行边界图](docs/RUNTIME_BOUNDARIES.md)。不将合成示例或模拟 PnL 视为真实市场或盈利证据。

模型诊断只读消费实时行情或真实录制事件，比较预测与随后可见的结果。录制事件经 Binance decoder、Session 和 Engine 复核当时可见状态；仅公开录制无法重建私有订单生命周期或账户事实。

## 当前工作区

| 目录 | 保留职责 |
|---|---|
| `crates/exchange-connectors` | 主程序、协议适配、Session、调度、持久发送门、恢复和 watchdog |
| `crates/mm-core` | 唯一事实内核、精确账务、订单状态机、风控、WAL、联合模型和 QVI |
| `crates/mm-sim` | 显式启用的录制数据导出、校准和数值 Oracle；不包含合成市场、虚拟成交或假设队列估计 |
| `tools/market-census` | 真实公开行情原始录制、L2 连续性质量检查（不含假设成交） |
| `deploy` | Binance 公开只读采集部署；实盘服务完整交付仍待完成 |
| `examples` | 明确标注的合成配置与离线样例，不代表账户规则 |

**项目不承诺旧二进制、旧 Release、旧 WAL 或旧 checkpoint 的向后兼容。** 当前版本只识别单一格式；破坏性发布前必须先独立确认真实交易所的未决订单和库存，然后从全新受控 epoch 恢复；旧日志只作事故证据，不得自动转换或覆盖。生产不运行训练、全域求解或策略晋级作业。`core-model`、`core-kernel`、`mm-sim-replay` 和 `account-economics` 是离线工具，不是并行实盘策略入口。旧的固定报价 runner、模拟市场与假设收益、独立市场路径统计以及重复公共采集示例已从当前活动源码删除；保留独立的 QVI 数值 Oracle、账务测试与真实观测校准工具，但不作为策略盈利证据。

`mm-sim-replay calibrate-release` 只接受通用 `release_calibration::Plan`；Plan 可声明 diffusion、mean-reverting/OU、Hawkes、延迟和观测似然拟合目标。它不读取假设队列成交，也不从公开行情生成 adverse-selection 校准值；发布模板中已有的 adverse-selection 参数不会被本命令拟合，不能声称已获真实自有成交数据支持。显式要求拟合但数据无法识别的目标会使校准失败；未声明的参数仍沿用模板值，不能视为已校准。旧 quote-edge 构造器仅留在 `offline-tools + test` 的执行管线夹具，不进入普通库或生产 CLI。正式模型发布仍由 `exchange-offline build-release` 生成、由 `exchange-offline verify-release` 校验并可重建制品。设计 §16.3 要求的完整联合模型、动作条件财富/转移核、继续价值误差证据及时间外验证尚未全部接通或由目标数据证明，当前制品不得据此标为生产完成。

## 公开只读入口

```sh
cargo run -p exchange-connectors -- --venue binance --environment live --symbol BTCUSDC query instruments
cargo run -p exchange-connectors -- --venue binance --symbol BTCUSDC serve --config examples/binance-service.json
```

BTCUSDC 是示例，不是最终选币结果。服务示例使用合成规则、交易能力关闭，不能改一个开关直接实盘。公开工具不需要账户凭据。

## 使用入口

- [最终设计](docs/FINAL_SYSTEM_DESIGN.md)规定目标行为、模型和交付条件。[实施状态](docs/IMPLEMENTATION_STATUS.md)列出当前已有能力及阻断项。
- [运行手册](docs/OPERATIONS.md)包含连接命令、配置、启停恢复和执行故障验收矩阵。[配置示例](examples/README.md)、[首次连接清单](examples/BINANCE_FIRST_CONNECT_CHECKLIST.md)和[公开采集部署](deploy/README.md)随部署工具分发。
- [行情录制](tools/market-census/README.md)和[离线工具](crates/mm-sim/README.md)说明各自工具的实际输入输出。
- 任务认领、提交和审核规则见[协作要求](AGENTS.md)。

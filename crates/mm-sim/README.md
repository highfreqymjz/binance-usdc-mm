# mm-sim

离线市场模拟器：独立盘口撮合、自有订单、延迟通知、故障场景、精确财富账务，以及三种基线和标定参考策略的配对比较。不认证、不向交易所发单。

生产策略不再通过一个只覆盖部分动作的本地 wrapper 接入。录制行情和 `recording::generate` 生成的高频行情都输出 Binance 格式帧，并由 `exchange-connectors::sim_replay` 经生产 Session、Engine、持久准入、虚拟 venue、私有成交/回执闭环处理。模拟结果只说明指定的模拟世界，不能替代真实账户和受控实盘证据。

## 生产决策闭环输入

`recording::Spec` 以 QR-Hawkes 或 adversarial `ProcessSpec`、`VenueConfig`、精确 `Units`、warmup/session 时长、事件/字节上限和种子生成确定性 Binance 帧。它从 `mm-sim` 的市场过程产生盘口增量、aggTrade、mark/index，并交给 `exchange-connectors sim-generate`。录制文件由 `sim-replay` 进入，生成规格由 `sim-generate` 进入。两种入口都经过同一个 Binance decoder、Session、Engine 决策与持久 command admission、虚拟 venue，以及 canonical 私有成交和回执。可用全局 `--venue binance --environment demo --symbol BTCUSDC` 选择运行身份。

生成器只生成外部市场路径；生产策略订单由 `sim_replay` 的虚拟 venue 执行，不会反馈改变已生成的外部路径。队列位置用 front/back 两个假设界定。需要策略订单反过来改变订单簿的独立实验时，使用下面的 `mm-sim` 独立撮合器；该结果不代表生产决策闭环。

```sh
cargo run --release -p exchange-connectors -- --venue binance --environment demo --symbol BTCUSDC sim-replay --service service.json --release model-release.json --options sim-options.json --l2 bn-recording.ndjson --market bnm-recording.ndjson --scratch /tmp/sim-replay-run --output replay-report.json
cargo run --release -p exchange-connectors -- --venue binance --environment demo --symbol BTCUSDC sim-generate --service service.json --release model-release.json --options sim-options.json --generator generated-market.json --scratch /tmp/sim-generated-run --output generated-report.json
```

`sim-replay` 输入 recorder 的 `bn`/`bnm` 行文件；`sim-generate` 输入 `mm_sim::recording::Spec` JSON。两者必须使用与 service/release 一致的合约单位。scratch 路径须不存在；报告包括输入 hash、生成种子/参数摘要、策略决策和模拟账户结果。

## 输入与输出

```sh
cargo run --release -p mm-sim -- <taker费率millibp> <每秒运营成本原子> [路径数] [秒数]
```

maker 费率按模拟的 Binance USDC 场景设为 0；taker 费率和运营成本必须显式输入。费用、funding 和现金残差进入精确财富核算。输出取自本次实际模拟路径，不使用候选收益的固定倍数作为基线，不打印固定历史测量结果作为当前结果。

## 解释边界

- 模拟策略只读取已交付消息，不读取真实队列或隐藏账户状态。
- 撤单位置、执行延迟、窗口外深度与退出估值是显式场景假设，敏感性范围不是市场置信区间。
- 回撤只在可执行深度充分时可精确估值；深度不足保留未知及带假设的上下界。
- 统计下界使用多重比较修正；偏态修正是近似，未抽到的罕见尾损不能由正下界排除。
- 独立参考和合成 fixtures 用于开发与反例，真实数据、生产策略对照和账户经济证据仍须独立交付。

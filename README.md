# Binance USDC 永续做市系统

系统用真实订单回答三个问题。这个价位排到自己的概率有多大，成交后价格怎样变化，单边成交后能以什么成本退出。统一 QVI 据此比较当前合法动作在完整库存周期内的预期净财富。

|何时更新|依据|结果|
|---|---|---|
|每次重要行情或执行事件|真实 L2、Trades、Own Orders、账户状态及冻结模型|QR-Marked Hawkes 更新记忆，Joint Bayesian 更新队列与隐藏成交后验，QVI 决定是否报价、价量、撤改、退出与复核时刻。|
|一批真实订单结果成熟后|事前预测、尝试、部分成交或删失、成熟 Markout、延迟与实际退出|时间外比较候选模型，更新预测参数及支持域，冻结新 ModelRelease。|

`mm-core` 持有单写者状态、净财富控制、硬风险、WAL 和订单 FSM。`exchange-connectors` 接入 Binance、保存来源证据并执行已授权指令。Shadow 使用真实市场数据并强制无发送。Real 需要独立的账户、资金和交易委托。

## 开发与使用

下一项经济验收从具体账户与合约开始。冻结真实费率、可交易点差、深度和时段，再追踪事前预测、Own Fill、Markout 与实际退出。当前已有模型和证据模块，实时 Maker 的经济资格、带库存续值和账户周期净财富仍需端到端验证。

- [最终设计](docs/FINAL_SYSTEM_DESIGN.md) · [架构复盘](docs/ARCHITECTURE_REVIEW_20261120.md) · [实施与验收路线](docs/IMPLEMENTATION_ROADMAP.md) · [源码差距与证据状态](docs/IMPLEMENTATION_STATUS.md)
- [开发协作与文件职责](AGENTS.md) · [数学假设与支持域](docs/MATHEMATICAL_ASSUMPTIONS.md) · [清理与迁移](docs/CLEANUP_AND_MIGRATION.md) · [历史数学核验](docs/MATHEMATICAL_ACCEPTANCE.md)
- [运行与核账](docs/OPERATIONS.md) · [部署](deploy/README.md) · [首次只读连接](examples/BINANCE_FIRST_CONNECT_CHECKLIST.md)

只读合约查询示例：

```sh
cargo build --locked --release -p exchange-connectors
target/release/exchange-connectors --venue binance --environment live --symbol SOLUSDC query instruments
```

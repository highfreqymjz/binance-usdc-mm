# Binance USDⓈ-M 线性永续做市系统

Trader 在单交易对上按真实财富、费用、风险、资金费和未结义务比较合法 Maker 动作，每侧最多一张普通挂单。市场事件和自身订单结果经同一 Core 提交，Trader 增量学习并在后台准备估值，订单管理器负责持久化与发送。Watchdog 独立保护和围栏接管。

- [最终生产设计](docs/FINAL_SYSTEM_DESIGN.md)是唯一生产行为与数学蓝图（K0–K9）；[#406](https://github.com/highfreqymjz/binance-usdc-mm/issues/406)及其子 Issue 仅定义交付与验收，不另立算法。
- [当前实现状态](docs/IMPLEMENTATION_STATUS.md)和[#485](https://github.com/highfreqymjz/binance-usdc-mm/issues/485)记录 M0–M5 的任务依赖、交接和实际证据。
- [数学与实机验收](docs/MATHEMATICAL_ACCEPTANCE.md)区分数学、实现、实际运行与净财富。
- [研发协作](AGENTS.md)、[参数来源](docs/PARAMETER_PROVENANCE.md)、[配置与证据](docs/CONFIG_AND_EVIDENCE_TRUTH.md)、[迁移](docs/CLEANUP_AND_MIGRATION.md)、[部署](deploy/README.md)和[运行与恢复](docs/OPERATIONS.md)分别用于交接。
- `docs/evidence/` 和 `docs/research/` 保存日期化证据和研究候选。生产合同与验收以现行入口为准。

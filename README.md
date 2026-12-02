# Binance USDⓈ-M 线性永续做市系统

目标是连续提供有经济价值的被动流动性、赚取真实净价差及有效库存周转收益。单交易对、每侧最多一张普通 Maker 单。唯一 Core 提交市场和订单事实；Marked QR-Hawkes、条件冲击响应、压缩 FIFO/命令规律和共享 T/C 构建实时价量曲面；后台准备库存 SMDP、队列 U 与日历修正。公共模型增量学习、私有仅最小执行校准；不训练策略。当前经济优化器比较 Keep/Cancel/Post/Amend，成交后及时补单，经 Order Diff、持久化与发送。Watchdog 独立保护。P99完整经济决策目标≤5ms、实际挂单覆盖/补单和净财富必须同版验收，不保证收益。

- [最终生产设计](docs/FINAL_SYSTEM_DESIGN.md)是唯一生产行为与数学蓝图（K0–K9）；[#406](https://github.com/highfreqymjz/binance-usdc-mm/issues/406)及其子 Issue 仅定义交付与验收，不另立算法。
- [当前实现状态](docs/IMPLEMENTATION_STATUS.md)和[#485](https://github.com/highfreqymjz/binance-usdc-mm/issues/485)记录 M0–M5 的任务依赖、交接和实际证据。
- [数学与实机验收](docs/MATHEMATICAL_ACCEPTANCE.md)区分数学、实现、实际运行与净财富。
- [研发协作](AGENTS.md)、[参数来源](docs/PARAMETER_PROVENANCE.md)、[配置与证据](docs/CONFIG_AND_EVIDENCE_TRUTH.md)、[迁移](docs/CLEANUP_AND_MIGRATION.md)、[部署](deploy/README.md)和[运行与恢复](docs/OPERATIONS.md)分别用于交接。
- `docs/evidence/` 和 `docs/research/` 保存日期化证据和研究候选。生产合同与验收以现行入口为准。

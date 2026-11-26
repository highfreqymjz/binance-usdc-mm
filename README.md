# Binance USDC 永续 Maker 优先 做市系统

[最终设计](docs/FINAL_SYSTEM_DESIGN.md) 是唯一生产数学与架构合同。观测驱动标记 QR-Hawkes、条件执行桥接与 Bayesian FIFO、风险敏感局部 Semi-Markov QVI、动态资金和订单域、Trader/Learner 增量异步闭环。正常 post-only Maker，主动退出仅在独立授权和实际 reduce-only 风险域内。Shadow 无发送，真实识别和 Real 独立授权。本文描述目标，不代表当前实机已通过。

| 阅读目的 | 文档 |
|---|---|
| 数学、经济目标、授权及流水线 | [最终设计](docs/FINAL_SYSTEM_DESIGN.md) |
| 实际生产迁移 | [实施顺序](docs/IMPLEMENTATION_ROADMAP.md)、[清理清单](docs/CLEANUP_AND_MIGRATION.md) |
| 双核心接口及配置 | [实施接口](docs/DUAL_CORE_IMPLEMENTATION_PLAN.md)、[配置来源](docs/CONFIG_AND_EVIDENCE_TRUTH.md) |
| 运行、发布和恢复 | [操作手册](docs/OPERATIONS.md)、[部署](deploy/README.md) |
| 验收与真实证据 | [验收](docs/MATHEMATICAL_ACCEPTANCE.md)、[状态](docs/IMPLEMENTATION_STATUS.md) |

# BTCUSDC 自适应高频 Maker 做市系统

在固定授权期内以真实净利润率为经营目标，以合格 Maker 名义成交率记录成交质量和同分排序，同时满足经营授权的利润率底线、运行风险与请求/资本资源上限、有限期损失触及概率上限和账户硬约束。Trader 是唯一的事实、账本与发送写者：它维护权威账本和盘口、解析 QR-Hawkes 记忆与低维条件执行信念，目标设计按经济有效域复用决定，失效时才用共享成交矩、低维库存续值和动态报价曲面更新经济比较，先持久化意图再发送。Learner 持续从已提交 Core WAL 增量学习公共市场律与执行律，按合格窗口更新约束影子价格，核对有限期续值证据并发布模型和快照。Shadow 与 Real 共用同一决策路径，发送由独立授权隔离。

当前源码已接通 ControlSnapshot 的发布、安装和生产消费。最新设计的迁移与验收进展见[实现状态](docs/IMPLEMENTATION_STATUS.md)。旧的逐订单利润证明、固定期限续行图、逐决策 Unix socket 求值与发布构建器均已删除。利润率底线用于组合经营资格；证据证明约束不可行时报告 OperatingConstraintInfeasible 并暂停普通增险。只读 `operating-report` 按两处平仓核账切面重算经营期的成交、费用、Funding 与实现利率。目标机持续运行、真实账户事实、执行律识别和盈利均为 NotVerified。

| 阅读目的 | 文档 |
|---|---|
| 数学、经济目标、授权及流水线 | [最终设计](docs/FINAL_SYSTEM_DESIGN.md)、[首版实施合同](docs/FINAL_SYSTEM_DESIGN.md#14-首版实施合同) |
| 源码落点与迁移边界 | [清理清单与交接](docs/CLEANUP_AND_MIGRATION.md) |
| 配置及参数来源 | [配置来源](docs/CONFIG_AND_EVIDENCE_TRUTH.md)、[参数来源](docs/PARAMETER_PROVENANCE.md) |
| 运行、发布和恢复 | [操作手册](docs/OPERATIONS.md)、[部署](deploy/README.md) |
| 验收与真实证据 | [验收](docs/MATHEMATICAL_ACCEPTANCE.md)、[状态](docs/IMPLEMENTATION_STATUS.md) |

生产路径以 BTCUSDC 为唯一交易合约，只用其市场观测与自身订单事实。最终设计 §3.4 允许的可选 BTCUSDT BBO 只读防御特征尚未接线，其启用以真实前瞻净增益验收为前提。Learner 分开校准公共市场律与私有执行律（含结构成交危险率的收缩修正），按依赖发布模型和有限期局部向量价值合同，Trader 本地比较合法动作。放行状态见[分阶段放行](docs/MATHEMATICAL_ACCEPTANCE.md#分阶段放行)。

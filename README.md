# BTCUSDC 自适应高频 Maker 做市系统

在固定授权期内最大化真实合格 Maker 名义成交率（USDC/s），同时满足经营授权的净利润率底线、运行风险与请求/资本资源上限、有限期损失触及概率上限和账户硬约束。Trader 是唯一的事实、账本与发送写者：它维护权威账本和盘口、解析 QR-Hawkes 记忆与低维条件执行信念，对每个事件在当前不可变 ControlSnapshot 下评价合法主动集的一步向量值，先持久化意图再发送。Learner 持续从已提交 Core WAL 增量学习公共市场律与执行律，在经营授权下求解固定续策的向量相对值与乘子，并发布模型和快照。Shadow 与 Real 共用同一决策路径，发送由独立授权隔离。

当前源码已把生产路径整体切换到最终设计 §8.3、§9、§14 的 ControlSnapshot 合同：旧的逐订单利润证明、固定期限续行图、逐决策 Unix socket 求值与发布构建器均已删除。利润率底线通过尺度归一化、限幅并可饱和的乘子作用于长期平均回报，不构成逐订单最坏情形利润门槛；证据证明约束不可行时报告 OperatingConstraintInfeasible 并暂停普通增险。只读 `operating-report` 按两处平仓核账切面重算经营期的成交、费用、Funding 与实现利率。目标机持续运行、真实账户事实、执行律识别和盈利均为 NotVerified。

| 阅读目的 | 文档 |
|---|---|
| 数学、经济目标、授权及流水线 | [最终设计](docs/FINAL_SYSTEM_DESIGN.md)、[首版实施合同](docs/FINAL_SYSTEM_DESIGN.md#14-首版实施合同) |
| 源码落点与迁移边界 | [清理清单与交接](docs/CLEANUP_AND_MIGRATION.md) |
| 配置及参数来源 | [配置来源](docs/CONFIG_AND_EVIDENCE_TRUTH.md)、[参数来源](docs/PARAMETER_PROVENANCE.md) |
| 运行、发布和恢复 | [操作手册](docs/OPERATIONS.md)、[部署](deploy/README.md) |
| 验收与真实证据 | [验收](docs/MATHEMATICAL_ACCEPTANCE.md)、[状态](docs/IMPLEMENTATION_STATUS.md) |

生产路径以 BTCUSDC 为唯一交易合约，只用其市场观测与自身订单事实。最终设计 §3.4 允许的可选 BTCUSDT BBO 只读防御特征尚未接线，其启用以真实前瞻净增益验收为前提。Learner 分开校准公共市场律与私有执行律（含结构成交危险率的收缩修正），按依赖发布模型和价值合同（平均收益相对值，或条件不足时的有限期限值），Trader 本地比较合法动作。放行状态见[分阶段放行](docs/MATHEMATICAL_ACCEPTANCE.md#分阶段放行)。

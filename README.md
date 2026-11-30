# Binance USDⓈ-M 线性永续做市系统

## 系统清理原则

新路径接管并通过恢复、核账与学习验证后，一并删除退役的实现、旧格式读写器、兼容分支、命令、配置、部署引用、专用测试及操作说明。生产只接受当前格式。释放旧数据前，先核对权威事实、未决义务及消费水位已完整交接。

本项目服务于单人维护、单交易对、双核服务器上的盈利型做市系统。每项复杂度都按三点判断：是否影响真实盈利能力，是否可能造成资金损失、重复下单或无法恢复真实仓位，是否影响模型依据真实数据持续自适应。三项均不受影响的功能应删除或合并。保留最小可靠的权威事实、未决义务、唯一账务入账、学习增量和恢复状态；优先消除重复持久化、重复归档认证、重复诊断、配置与入口。迁移必须先切换并核实实际消费者，不得削弱风险保护或未经授权开启真实交易。历史运行证据保持原样。

在固定授权期内以真实净利润率为经营目标，以合格 Maker 名义成交率记录成交质量和同分排序，同时满足经营授权的利润率底线、运行风险与请求/资本资源上限、有限期损失触及概率上限和账户硬约束。Trader 是唯一的事实、账本与发送写者：它维护权威账本和盘口、解析 QR-Hawkes 记忆与低维条件执行信念，目标设计按经济有效域复用决定，失效时才用共享成交矩、低维库存续值和动态报价曲面更新经济比较，先持久化意图再发送。Learner 持续从已提交 Core WAL 增量学习公共市场律与执行律，按合格窗口更新约束影子价格，核对有限期续值证据并发布模型和快照。Shadow 与 Real 共用同一决策路径，发送由独立授权隔离。

当前源码已接通 ControlSnapshot 的发布、安装和生产消费。最新设计的迁移与验收进展见[实现状态](docs/IMPLEMENTATION_STATUS.md)。旧的逐订单利润证明、固定期限续行图、逐决策 Unix socket 求值与发布构建器均已删除。利润率底线用于组合经营资格；证据证明约束不可行时报告 OperatingConstraintInfeasible 并暂停普通增险。只读 `operating-report` 按两处平仓核账切面重算经营期的成交、费用、Funding 与实现利率。目标机持续运行、真实账户事实、执行律识别和盈利均为 NotVerified。

| 阅读目的 | 文档 |
|---|---|
| 数学、经济目标、授权及流水线 | [最终设计](docs/FINAL_SYSTEM_DESIGN.md)、[首版实施合同](docs/FINAL_SYSTEM_DESIGN.md#14-首版实施合同) |
| 源码落点与迁移边界 | [清理清单与交接](docs/CLEANUP_AND_MIGRATION.md) |
| 配置及参数来源 | [配置来源](docs/CONFIG_AND_EVIDENCE_TRUTH.md)、[参数来源](docs/PARAMETER_PROVENANCE.md) |
| 运行、发布和恢复 | [操作手册](docs/OPERATIONS.md)、[部署](deploy/README.md) |
| 验收与真实证据 | [验收](docs/MATHEMATICAL_ACCEPTANCE.md)、[状态](docs/IMPLEMENTATION_STATUS.md) |
| 研究、Codex 实现与跨会话恢复 | [研究索引与工作流](docs/research/README.md)、[协作入口](AGENTS.md) |

每个实例绑定一个交易对、结算资产和账户。同一基础资产的另一合格永续可提供参考 BBO。公共 Learner 在同一批后续观测上比较启用和禁用参考特征的模型，发布时保留两项似然。Shadow 与 Live 共用 Trader、Learner 和风险控制。Live 的状态字段 `phase` 按当前有效决策、授权及保护条件报告 observation、identification 或 operating。Learner 分开校准公共市场律与私有执行律（含结构成交危险率的收缩修正），按依赖发布模型和有限期局部向量价值合同，Trader 本地比较合法动作。放行状态见[分阶段放行](docs/MATHEMATICAL_ACCEPTANCE.md#分阶段放行)。

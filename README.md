# BTCUSDC 自适应高频 Maker 做市系统

在固定授权期内最大化真实 Maker 名义成交额，同时满足净利润下限、损失触及概率上限和账户约束。成交额相同取较高利润。Trader 处理事实、保护账户并发送，Learner 更新联合预测与可行续策。Shadow 与 Real 共用经济路径，发送独立授权。当前实现接通根部 Maker 成交额区间排序、固定授权终点的成交额冻结、单次候选求值的前驱回传，以及基于两处平仓核账切面的只读经营期报告。报告逐笔核对成交与现金身份，并重算精确交易现金差。授权期绝对利润下界缺失时，发送入口拒绝普通新增风险。运行时按订单索引活动订单、待核账终态及未结委托，按消费者报告 WAL 留存水位，并提供已封口事故的归档命令。目标机和真实账户的验收仍为 NotVerified。连续联合后验在聚合成交缺少可用连续时钟时暂停，权威收据仍入账。显式覆盖批次已有拟合入口，前瞻、递推、恢复和预测仍待贯通真实覆盖边界。当前能力和待验收项见[实现状态](docs/IMPLEMENTATION_STATUS.md#当前实现)及[Issue 跟踪](docs/IMPLEMENTATION_STATUS.md#issue-跟踪)。

| 阅读目的 | 文档 |
|---|---|
| 数学、经济目标、授权及流水线 | [最终设计](docs/FINAL_SYSTEM_DESIGN.md)、[首版实施合同](docs/FINAL_SYSTEM_DESIGN.md#14-首版实施合同) |
| 实际生产迁移 | [清理清单与交接](docs/CLEANUP_AND_MIGRATION.md) |
| 配置及参数来源 | [配置来源](docs/CONFIG_AND_EVIDENCE_TRUTH.md)、[参数来源](docs/PARAMETER_PROVENANCE.md) |
| 运行、发布和恢复 | [操作手册](docs/OPERATIONS.md)、[部署](deploy/README.md) |
| 验收与真实证据 | [验收](docs/MATHEMATICAL_ACCEPTANCE.md)、[状态](docs/IMPLEMENTATION_STATUS.md) |

目标生产路径以 BTCUSDC 为唯一交易合约，在利润率、风险及资源约束内最大化合格 Maker 名义成交率（USDC/s）。可选 BTCUSDT BBO 仅在前瞻净增益得到验证后作为只读防御特征。Learner 分开校准公共市场与私有执行，按依赖发布模型和续值，Trader 本地比较合法动作。上段描述当前旧经济路径的实现证据。新路径放行状态见[分阶段放行](docs/MATHEMATICAL_ACCEPTANCE.md#分阶段放行)。

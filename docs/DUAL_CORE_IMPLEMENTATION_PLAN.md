# 双核心实施接口

数学和运行合同以[最终设计](FINAL_SYSTEM_DESIGN.md) §2–12 为准。两个长期核心共享 mm-core 和 exchange-connectors；没有第二个经济控制器。

| 边界 | 交付接口 |
|---|---|
| Trader → Learner 真实证据 | 完整有序增量、事实身份、覆盖和水位；统计/标签不可 latest-only |
| Trader → Learner 经济任务 | 不可变当前快照、实际时间和授权；单活动任务及可替换的最新待处理任务 |
| Learner → Trader 模型 | 可兼容的市场观测及执行桥接参数、模型身份、统计资格和支持域 |
| Learner → Trader 策略 | 状态域、有效期、证据水位、执行代际、基准/候选价值区间、风险及动作 |
| Trader → 交易所 | 实际账户和规则复验、真实可达风险、持久发送意图及独立发送权限 |
| 重启 | 原子当前状态、未决命令、统计和消费水位、待成熟标签及真实交易所核账 |

Trader 仅执行有界热路径：事实、解析公共记忆、局部条件执行更新、策略消费、风险与发送。重型未来积分及 QVI 由 Learner 执行；Shadow/Real 共用经济路径。具体迁移见[清单](CLEANUP_AND_MIGRATION.md)，完成条件见[验收](MATHEMATICAL_ACCEPTANCE.md)。不以接口存在代替生产消费者验收。

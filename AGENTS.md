# 仓库协作规则

以[最终设计](docs/FINAL_SYSTEM_DESIGN.md)、[双核合同](docs/DUAL_CORE_IMPLEMENTATION_PLAN.md)和[删除清单](docs/CLEANUP_AND_MIGRATION.md)约束生产代码。变更授权、数学或运行行为时同步配置来源、验收与操作文档。历史审计保留原始结果。

使用共享 main 工作区，保留并发修改，提交前核查内容并同步同一远端 main。维持两个 Rust crates、唯一账本、单写者和独立 watchdog。不得引入 CI、第三策略 crate、回放、回测或虚拟成交。真实发送须独立授权。所有新风险和被动处置均遵守 post-only。主动减仓通过同一效用控制器的 Reduce 动作，须验证授权、所有可达库存及交易所 reduceOnly 语义。

核对实际交易所事实、整数金额、发送前持久化、去重、未决命令和请求预算。Learner 只异步发布；Trader 校验实时域。对未实测内容标记 NotVerified。运行验收见[操作手册](docs/OPERATIONS.md)与[数学验收](docs/MATHEMATICAL_ACCEPTANCE.md)。

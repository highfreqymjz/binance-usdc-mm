# 单合约范围核对

当前公开验证品种为 ETHUSDC。生产范围由 deploy/live.json 与 daemon/configuration.rs 的 validate_execution_scope 共同限定。合约、账户、环境及授权须分别核对。旧 SOLUSDC 记录只用于对应历史身份，不能授权 ETHUSDC。

## 22ab1720 之后的历史静态检查

| 核对项 | 源码结论及处理 |
| --- | --- |
| 多交易所、多环境 | lib.rs 只有 Binance 和 Live。保留 CLI 与序列化身份。rest.rs 将所有读请求的 GET 和合约参数统一构造。账户限制查询仍不带合约过滤 |
| 多品种、多账户 | 未发现联合配置资金或优化多个合约的生产入口。账户全量回报、交易所全部合约列表及其他仓位检查用于核账。protocol/metadata.rs 只对目标合约一次提取六项过滤器，重复项仍拒绝 |
| 普通 Taker、多层挂单、策略切换 | control/select.rs 每侧只允许一个目标。engine/quote_eligibility.rs 拒绝同侧多命令及经济计划中的 Reduce。多个候选价格用于择一，未发现多层下单或普通 Taker 选择入口。保留 GTX 限价、保护性 IOC 限价和市价减仓的能力验证 |
| 手续费 | decide、surface、reward 未见动态交易费率估值。真实回报佣金、资金费率结算和交易所强平规则分别保留。紧急退出若收取 Taker 佣金，模型没有提前预留这笔费用 |
| 独立学习、Shadow 和模拟 | main.rs 的 Mode 和部署入口未见这些运行模式。修正 lib.rs 的独立学习进程旧说明。保留 Trader 内模型发布、Hawkes 更新、FIFO 校准及独立 Watchdog |
| 统计与参数 | 删除合约元数据中两套完整字符串列表的构造和持有，只保留三个实际消费的能力标记。成交角色统计服务实际成交报告和 Maker 校准。未逐项证明所有模型参数都有消费者 |
| 市场与资金复用 | 一次解析内嵌发布授权，仍逐实例检查杠杆和健康期限。报价腿一次解析方向、价格及新挂单身份。margin.rs 的 plan_risk_cut 在一次决策中共享账户，check_maker_send 需要发送时的新证据。纯撤单不要求报价网格，保留 account_obligations 与 control_account_cut 的区别 |

本轮只做静态核对。Instrument 的 Rust 公共字段发生变化，仓库内消费者已同步。CLI 输出字段和持久化格式未在本轮修改。并行修改另行管理，未验证编译、运行行为和性能。

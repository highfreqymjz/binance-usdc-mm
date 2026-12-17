# 实施状态

2026-12-17　本地源码已连接连续双侧报价、订单差分、持久化准备、Attempt 和 ws-fapi 发送入口。显式设置 MM_QUOTE_READ_ONLY 时禁止 Post 和 Amend。保护撤单、减仓与核账独立运行。本地 mm-core 库测试 39 项通过。未部署或发单，尚无新版本实盘发布和报价证据。生产资格 NotVerified。

- [实现合同与边界](QUOTE_IMPLEMENTATION.md)
- [数学定义](FINAL_SYSTEM_DESIGN.md)
- [调用链](CALL_PATHS.md)
- [订单反馈](ORDER_FEEDBACK.md)
- [资金与授权不变量](SYSTEM_INVARIANTS.md)

## 每次启动的边界

- 服务启动时，已有账户在持锁期间读取一次 core.wal，对同一份账户快照做接管、身份与授权校验后再写入新会话。单独的 validate-execution 仍可只读检查。不得通过删除账户文件重置交易责任。
- 新进程从 State::new 与 Learning::new 开始。旧行情、模型参数、预测窗口与报价目标不回放。已闭合操作时钟与驻留证据按[恢复合同](EXECUTION_OBSERVATIONS.md)校验。未决命令、成交账务、额度、保护与接管记录继续生效，仓位须重新核账。
- 资金参考只依赖账户、官方请求期限、公开响应支持和资金费日历。已恢复命令计数只用于核账。仅同部署真实测量可延续时延统计。新的结果计数依当前会话核账。
- 只接受对应操作实测时延和订单在场驻留证据。全新会话若没有独立观测来源，普通挂单可能持续不可用。missing_operation_clocks 和 missing_residence_clock 披露缺口。公共学习可继续，保护撤单独立。
- 持锁账户按组件复用未变化的命令、订单、配置和账本编码。非活动账户副本按变化块写入，双文件持锁交换并同步目录。仍需容纳两份账户内容，不能删除正式账本。

本地 STATE_VERSION 为 267，MODEL_SCHEMA_VERSION 为 97。报价限定在可见和外部同侧最优价或更深档位。外部展示量逐场景复核，失去排位证据的订单优先撤回。缺少可识别证据时不允许新增相应风险。未验证首单可达性、内存增长、决策耗时、断电恢复或实际交易表现。

内部格式以源码 STATE_VERSION、MODEL_SCHEMA_VERSION、SNAPSHOT_SCHEMA_VERSION 为准，不提供旧格式迁移。本地源码状态不能代表生产版本。实际响应覆盖、可用手数、排队时间、成交后变化与净财富需要单独的生产证据。

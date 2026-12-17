# 实施状态

2026-12-17　本地源码已连接连续双侧报价、订单差分、持久化准备、Attempt 和 ws-fapi 发送入口。显式设置 MM_QUOTE_READ_ONLY 时禁止 Post 和 Amend。保护撤单、减仓与核账独立运行。本次启动清理仅做 Rust 语法解析和源码检查，未编译、测试、部署或发单。生产资格 NotVerified。

- [实现合同与边界](QUOTE_IMPLEMENTATION.md)
- [数学定义](FINAL_SYSTEM_DESIGN.md)
- [调用链](CALL_PATHS.md)
- [订单反馈](ORDER_FEEDBACK.md)
- [资金与授权不变量](SYSTEM_INVARIANTS.md)

## 每次启动的边界

- 服务启动时，已有账户在持锁期间读取一次 core.wal，对同一份账户快照做接管、身份与授权校验后再写入新会话。单独的 validate-execution 仍可只读检查。不得通过删除账户文件重置交易责任。
- 新进程从 State::new 与 Learning::new 开始。旧行情、模型参数、预测窗口、报价目标和学习样本不回放。未决命令、成交账务、额度、保护与接管记录继续生效，仓位须重新核账。
- 资金与市场参考的构造不等待私人指令时延。构造成功不等于可以下单。fair::projection 和 Calibration::select 仍要求实测指令与已闭合驻留证据。空白会话尚未证明能取得首笔证据。公开通道往返不能标记为真实订单回报。

内部格式以源码 STATE_VERSION、MODEL_SCHEMA_VERSION、SNAPSHOT_SCHEMA_VERSION 为准，不提供旧格式迁移。本地源码状态不能代表生产版本。实际响应覆盖、可用手数、排队时间、成交后变化与净财富需要单独的生产证据。

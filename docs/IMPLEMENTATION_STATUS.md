# 当前实施状态

更新：2026-11-10，实施复核。目标只由 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md) 定义；工作顺序与归属只在 [AGENT_COORDINATION.md](AGENT_COORDINATION.md)，验证记录在 [VALIDATION_LOG.md](VALIDATION_LOG.md)。本文不作为第二份设计或TODO。

## Git 与交付边界

已fetch并核实：当前分支 `coord/architecture-baseline-20261110` 无unmerged文件、无冲突标记；远端 draft PR #59 为 MERGEABLE。用户已有未提交实现先保存为 `d25e7ff` 再审查，不丢弃有效改动、不恢复旧生产入口。修复使用独立提交与独立审核；PR仍未合入main，不能将本分支能力称为main已交付。

## 当前实现与修复

| 部分 | 已有行为及本轮处理 | 证据边界 |
|---|---|---|
| 统一程序 | exchange-connectors提供query/capture/replay/model/serve/control/watchdog；mm-core共享事实、模型、风险、账务、WAL | 存在模块不代表自动做市链完整 |
| 适配合同 | trait、registry、synthetic已存在 | Context仍绑定Venue枚举；第三适配器未走生产daemon；新双所facade不完整 |
| 双所执行 | 既有execution/stream/driver路径保留；移除新facade重复且错误的签名/金额/回执实现 | 新facade的连接、订阅、query/send明确Unsupported，能力全关闭，不能拿假成功替代实现 |
| 恢复 | 未收到或落后于要求的私有watermark均阻止恢复 | 仅修复核对函数；auto_recovery仍从已见source生成watermark，不能证明全部必需流完整覆盖 |
| Session事实事务 | 撤回continuous有值而Delivered为空的错误接线；BookInvalid可落账；engine拒绝不推进Session游标 | Session当前仅提交canonical事实；SupportDomain参数暂保留兼容但未消费，模型自动接线尚未完成 |
| 观测桥 | snapshot bid极值、delta完整价格更新和局部事务有改进 | reference/mark、ticker/BBO、多事件标签、私有事件、数量/库存支持域仍需按冻结schema完成 |
| 缓存与误差 | 本轮由F独立工作树修复状态身份、制品hash、冷热检查、容量和事件尾误差 | 以本轮验证日志的集成结果为准；不由缓存单测推定完整模型就绪 |

旧 `binance-mm` 生产二进制已删除，历史回归隔离在 `tests/legacy-regression`，不参与生产运行。不能为了清理名字而删除仍有覆盖价值的测试。

## 尚未达到生产完成的阻断项

| 范围 | 当前缺口 | 任务 |
|---|---|---|
| 公共接口 | 持有连接的生命周期、真实订阅ACK、标准事实/查询/UNKNOWN/预算、配置注册和第三adapter生产入口 | A #52 |
| 双所实现 | 通过公共合同复用已验证wire/精确单位/回执；官方逐端点和账户能力conformance | B #53 |
| 调度与恢复 | 持续满队列下tick饥饿、同步REST阻塞、receive/apply时间混用、必需私有流完整性、停机/重启/接管故障 | C #54 |
| 模型输入 | 已提交canonical状态→版本观测schema/Delivered→联合后验，含私有事实和无消息推进；模型失败不得吞事实 | D #55 + F #57，C负责入口 |
| 计算与运行界 | 固定发布模型、完整财富/终端/路径风险计算、有界有限候选和运行资源证明；全域参考求解留离线 | F #57 |
| 产品验收 | 独立fault/conformance、MSRV/CLI/依赖、发布manifest、可用执行/应急配置及升级回滚 | E #56 + G #58 |
| 真实证据 | 产品权限、当前费率、连续账户恢复、执行延迟、费用后优势和容量 | 按设计16.4阶段验收，未授权不下单 |

## 验证口径

本轮先记录失败再修复，具体命令和结果见验证日志；历史231通过和旧缓存探针失败不再代表当前工作树结果。模拟、工程、真实连接、资金执行、经济有效分开报告。公开Kraken历史smoke、Binance历史HTTP451不能替代此次环境验收，不绕过访问限制。本轮没有读取私有账户或发真实订单。

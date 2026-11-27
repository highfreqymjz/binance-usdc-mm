# 权威终态查询、持久尝试时钟与冲突保账

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

> 证据索引（2026-11-20）。命令终态与恢复时钟，供区分未确认撤单、拒单、真实成交和删失。 下文的日期、SHA 和运行结果按原记录解释。[当前实施状态](../IMPLEMENTATION_STATUS.md)

本批以 `0e17025f6c067d1fceb894925a70e5422197e45e` 为基线，继续处理 #54/#55/#96 的实际恢复路径。不是 §16 完整交付证书。

## 实现与反例

1. `JointObservation::Reconciliation` 增加 `completions`；`JointPosterior.confirmed_completions` 记录已确认事实，`completed_commands` 只记录首次流通知。`PendingCommandCompletion.queried` 参与 Value 状态身份。查询只条件化已发生终态的支持，不乘通知到达率，不把查询间隔视为已知无消息。查询后第一次通知继续使用同 K 的原到达率，不再次删除已知订单、移动库存或记财富。缺口中 lost 状态不被查询伪装成收到。
2. Session 将正的不可变终态查询翻译成 `Fact::OrderTerminal` 和 Reconciliation。缺少逐笔成交时保持待核账及 UNKNOWN，实际迟到 Fill 才记账。非终态 snapshot、空历史页及现金查询没有因此获得无成交似然。原始查询响应先持久化。
3. `Intent.attempted_ns` 为必填 nullable 字段；只由持久 `Event::Attempt` 写入，Prepared/Waiting 为 null。旧代码在写入回包后将 Core 时钟推进至接收时刻，再要求 query_started≥当前时钟，导致正常非零 REST 延迟被误拒。现要求 query_started≥真实 attempt；无 attempt、早于 attempt 或不匹配订单身份仍拒绝。
4. 旧的累计终态与新消息冲突时，终态处理只记录持久模型故障与核账要求，不让同消息中独立验证过的真实 Fill 回滚。保留原 claim 和原始 WAL 中两份证据，不用更大的累计数伪造逐笔成交。固定检查经过真实 Engine 提交、重复消息、checkpoint/WAL 恢复，验证账务不丢失。
5. 离线 CLI 将允许命令归属收敛为一个函数，修复 `export-action-evidence` 和 `learning-report` 有实现却被 `exchange-offline` 门拒绝的问题。主进程仍拒绝离线命令，离线入口仍拒绝运行命令。

## 格式与证据边界

State22 / Release9 / Joint law3 / builderv7。旧 State21 fixture 删除；当前 fixture 用 Rust 正式编码、解码和状态摘要验证。旧固定状态中没有 attempt 时间的已结束命令显式保持 null，不从创建时刻捏造尝试时刻。无生产兼容解码路径。

实际定向结果：`joint_notification_invariants` 29/29（owner执行）；`engine::` 46/46；`runtime_invariants` 17/17；`session::recovery_continuity_tests` 8/8；`receipt_freshness_invariants` 2/2（owner执行）；`learning_report::tests` 7/7；`safe_exit` 12/12。全部 workspace/all-targets/offline-tools 的 locked/offline 编译通过。Core 冲突测试已通过真实 WAL 恢复；Session 固定 REST 字节测试确认正常延迟不被拒且累计终态不产生缺失 Fill。

`cargo fmt --all -- --check` 和 `git diff --check` 通过。实际构建 `exchange-offline --no-default-features --features offline-tools`；两项受影响命令用不存在的输入路径检查，均到达对应读取器并返回文件不存在，未再被入口门拒绝、没有产生业务输出。这只验证命令路由，不宣称真实学习数据合格。

当前未完成项仍包含连续观测密度及过滤误差、连续 t/X/b/r Value、完整联合动作的统计经济支持/候选外界、一般多新 Fill 报文及重发/并发 IOC、同 K 隐藏首次越界及一般退出。查询恢复实现不能替代这些能力。

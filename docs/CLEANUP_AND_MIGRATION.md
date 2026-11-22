# 清理与迁移边界

本文件约束架构收敛期间的代码和文档清理。清理目标是让单一联合模型和真实执行闭环更清楚，不能以减少文件或代码行数作为正确性标准。功能消费者、持久化兼容和恢复路径必须先核对，再移除实现。

## 2026-11-22：双计算核心迁移（最新规范）

[双核心最终实施合同](DUAL_CORE_IMPLEMENTATION_PLAN.md) 是当前主线。目标为**两个 OS 计算进程、一套数学模型、一份交易权威**。`learner-evidence` 已实现常驻 WAL 消费和恢复。Trader 仍负责安装与协调，`model-build` 负责受限的短命构建任务。进程内学习路径的删除条件是对应消费者完成迁移，并能从相同 WAL 切点恢复。实现进度与目标机验收见[实施状态](IMPLEMENTATION_STATUS.md)。

|当前模块|目标归属|不能丢失的合同|
|---|---|---|
|WS/REST、session、daemon、Core WAL、FSM、账务、硬风控|Trading Core|唯一交易入口、单写者、durable-before-send、真实 UNKNOWN/CancelPending 与保护|
|model_lifecycle Collector/Fit/Score、training_export|独立常驻 Learning Core|只读 WAL cut 续读、WorkerLag 和 SourceGap 分别处理、独立 OOM/重启|
|release_calibration、release_builder、model-build|Learner 管理的受限构建任务|候选预认证、版本化核/价值/后验、Trader 轻量原子激活|
|joint::online::OnlineFilter、joint/fitting|Learner 统计/参数估计及 Trader 在位记忆|固定核似然不等于任意新参数的充分统计，真实预热不虚构静默|
|joint/qvi、qvi_runtime/window|Trader 根动作求值、Learner 编译 continuation|同一核/T/g、未评动作上界及传播误差明确，不重算整图也不假装全域最优|
|learning_store、action_evidence|单一真实订单成熟证据链，Learner 只读|事前动作、ACK、Fill、删失、Markout、费用、Funding 和库存退出可关联|

#241–#258 已包含共享窗口/核、WAL 补读、独立构建进程及 cgroup、增量订单证据、在线固定核 Hawkes 统计和 IPC 交接去重。复用这些实现，不应为迁移而重复造新框架。原 SHA 的历史数学与真实现场日志保留不变；新目标机运行验收按 [实施状态](IMPLEMENTATION_STATUS.md) 追加，不得将编译成功写成已验收。

## 不可丢失的生产能力

- 精确整数账务、费用和资金核算，账户与订单事实的来源身份及水位。
- WAL durable-before-send、订单 FSM、UNKNOWN 与 CancelPending 语义、当前合同的幂等恢复。
- 硬风险、账户/资本/时钟/请求预算、独立 watchdog、核账、保护性撤单及合法减险。
- 自有订单预测、发送尝试、部分 Fill、通知延迟、删失、成熟 Markout、退出和净财富学习证据。
- 同一联合状态和生成元的事件去重，以及真实事件重放所需的可复现记录。

这些能力不可因新模型、无活跃订单或短期没有 Fill 而直接删除。本次 QVI 切换不设旧决策兼容或降级入口。旧证据按原版本保留；不把旧 WAL 改写为新版本。切换前须核对未决订单与库存，不能以换目录代替核账。

## 可以收敛的模型与工具路径

经济策略只保留一个 `mm-core` 联合状态、物理核和 QVI。`exchange-connectors` 负责交易所事实、协议、运行入口和传输。Shadow、Recorder、学习报告或 Watchdog 可以是工具和安全组件，但不得形成第二套经济策略、订单 FSM、账本或 WAL。

旧预测器、直接策略、MPC、Alpha、模拟撮合、虚拟 Fill/PnL 或严格数值工具只有在确认无生产消费者、无证据读取者且无恢复依赖后才能移除或隔离。策略模拟盈利平台不作为产品交付。必要的确定性真实事件重放、账务检查和协议异常测试属于安全验证，应保留。

全域严格 `U_safe`、任意连续首达或一般高维残差证明，只有在实际动作价值、硬风险或终端财富界中有明确消费者时才作为在线阻断交付。移除此类旧路线前，需保留有效局部结果、证明适用域、反例和历史 SHA，且不得删除仍被新联合传播或风险消费者使用的误差界。

## 模块迁移清单

|模块|迁移动作及验收|
|---|---|
|`projection.rs`、`qvi_runtime/window.rs`|经济配对消费当前端点的后验误差，另报表示模型、统计校准与硬风险。未获误差传输证明的读取用途不把点估计冒充区间。|
|`continuation_bound.rs`、`disposal_bound.rs`、`path_risk.rs`|以带仓、在途订单、被动退出失败和真实 `T/g` 核对续值。另验实际策略下的首次越界风险。|
|`release_builder.rs::resolve_sizing`、`joint/parametric.rs`|以紧凑整数域和按需后继替换逐手数、全组合展开。核对小域覆盖、大域内存及未评范围。|
|`belief_qvi`、`blocks.rs`、`evolution.rs`|按共享可见因子和行动相关隐藏状态条件化。压缩后核对联合成交、财富及风险界。|
|`cme_fsp`、`gaussian.rs`、`first_arrival`、`cell_enclosure.rs`|保留有在线概率、误差或风险消费者的算子。其余算法在调用关系、支持域和替代证据明确后才能退出热路径。|
|`learning_store.rs`、`action_evidence`、`adverse_selection.rs`、`learning_report.rs`、`prequential.rs`、`release_calibration.rs`|共享来源水位、成熟标签和删失口径。按订单核对离线拟合与报告，验证校准参数由联合核消费。|
|`exchange-connectors/src/lib.rs`、`adapter.rs`、`adapters/binance.rs`|`Venue::execution_adapter()` 将 Binance 路由到内置 `BinanceAdapter`。迁移旧注册表调用时，逐项核对行情与私有流、命令编码、服务查询及恢复查询。|

## 删除或替换前的核验

1. 搜索源码、配置、命令行、测试、部署脚本、文档和外部数据读取方的消费者。
2. 确认是否写入 WAL、模型发布、账户档案或可恢复状态，以及旧版本是否仍需读取。
3. 指定替代实现和迁移顺序，先让消费者切换，再移除旧写入或代码路径。
4. 用真实来源事件覆盖重复、乱序、部分成交、超时、UNKNOWN、重启、断流和未决订单场景。
5. 保留删除前后的证据和明确支持域。无法确认的消费者或恢复兼容性标为 Unknown，先隔离而不是破坏性清理。

## 文档与分支规则

本仓库当前规范以[双核心实施合同](DUAL_CORE_IMPLEMENTATION_PLAN.md)、根目录 `AGENTS.md`、`docs/FINAL_SYSTEM_DESIGN.md`、`docs/IMPLEMENTATION_ROADMAP.md`、`docs/MATHEMATICAL_ASSUMPTIONS.md`、`docs/IMPLEMENTATION_STATUS.md` 和 `docs/OPERATIONS.md` 为准。历史路线和证据可以保留，但需标注其版本范围及是否仍具规范效力。

本任务沿用用户指定的 `binance-usdc-mm` 主线共用工作目录。协作前检查工作树和暂存区，避免覆盖其他未提交改动。当前交付条件由[实施路线](IMPLEMENTATION_ROADMAP.md)维护。按日期记录的数学核验和运行证据保留各自的版本身份。

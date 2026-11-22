# Binance USDC 永续做市系统

**最终目标：一个权威 Trading Core + 一个独立 Learning Core，共用唯一 QR-Marked Hawkes、Joint Bayesian、Fill–Markout–Queue–Exit 联合核与固定 T/g 的净财富 QVI。** 只有 Trader 持有真实账本、订单 FSM、WAL、风险及发单权限；Learner 无发送权，负责可续接统计、模型拟合、候选发布及可复用 continuation。无第二套策略、RL 或独立库存投票器。

|计算闭环|必须计算什么|不得做什么|
|---|---|---|
|Trading Core（事件驱动）|真实 L2/Trades/Private/Account → Hawkes 增量记忆、联合后验 → 根动作首达与局部 QVI → 合法报价/撤改/库存/复核 → WAL 与执行|行情热路径不得进行完整模型重拟合或重复编译巨型 Bellman 图|
|Learning Core（独立进程）|读已提交 WAL、预热/统计、Hawkes/Regime/Queue/Delay/Fill–Markout–Exit 拟合、失配监控、候选比较、共享核与 continuation 编译|不得下单、写第二份交易账本、伪造 Shadow Fill 或自动扩大资本权限|

**当前状态（2026-11-22）**：#241–#258 已合并共享数据、独立短命模型构建进程/cgroup、WAL 补读、共享核、增量 Hawkes 统计、数据交接去重等基础工作。但模型生命周期仍由交易服务管理；**独立常驻 Learner 和跨事件/跨进程 continuation 还不是已交付能力**。最后一次有来源的东京真实 Shadow 曾安装模型但没有形成后验/QVI；真实 Maker 经济资格及净盈利均未证明。

规范与执行入口：[双核心实施合同](docs/DUAL_CORE_IMPLEMENTATION_PLAN.md) · [最终模型与交易设计](docs/FINAL_SYSTEM_DESIGN.md) · [交付路线](docs/IMPLEMENTATION_ROADMAP.md) · [当前实施状态](docs/IMPLEMENTATION_STATUS.md) · [Agent 协作](AGENTS.md) · [数学假设](docs/MATHEMATICAL_ASSUMPTIONS.md) · [代码迁移](docs/CLEANUP_AND_MIGRATION.md) · [运维](docs/OPERATIONS.md) · [部署](deploy/README.md)。[2026-11-20 架构复盘](docs/ARCHITECTURE_REVIEW_20261120.md)和 [数学验收](docs/MATHEMATICAL_ACCEPTANCE.md) 是按原 SHA 保存的历史材料。

## 当前只读用法（非未来双核启动器）

~~~sh
cargo build --locked --release -p exchange-connectors
target/release/exchange-connectors --venue binance --environment live --symbol SOLUSDC query instruments
~~~

# Agent 协作规则

先读[经济与权限规范](docs/FINAL_SYSTEM_DESIGN.md)、[四轮交付及唯一关闭表](docs/CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md)、[A/B 文件边界](docs/AGENT_IMPLEMENTATION_PLAN.md)和[证据状态](docs/IMPLEMENTATION_STATUS.md)。#107 统一协调。

**开发无需等待证明。** 可以先实现模型、编写反例、运行确定性检查和硬无发送 Shadow，再补齐证据。下面的验收要求用于判断结果能支持什么结论，不是开始或继续写代码的前置条件；诊断结果不自动获得 Real 权限。

## 生产和数学红线

- **只有两个 Rust crates**：`mm-core` 唯一持有真实 Canonical/Joint Kernel、QR-Marked Hawkes、Joint Bayesian b(Z,Θ)、净财富 Bellman/QVI、风险/账务、WAL 和订单 FSM；`exchange-connectors` 只负责真实 Binance 观察与协议/账户/请求预算/传输/服务。只有真实无发送 Shadow 与**另外取得明确用户及交易所许可的** Real 两种交易模式；Recorder、离线构建、Watchdog、Query 不是独立经济策略。
- **一个固定绝对经济终点 T 和真实处置 g**，完全考虑在途订单、未通知成交、费用/Funding、延迟/失联/退出失败与授权资源。普通新增风险仅在实际账户合法且 Maker=0、Post-only 的合同下申请资格；主动成交限另外授权的减险/处置。收益目标为**可清算期望净财富**，成交量仅 KPI；不能保证盈利。
- **保留 Hawkes+Bayesian+QVI，不新建第二策略。** Residual、Coupled Advantage、GeneratorOnPotential、Policy Bounds、结构化合法价量分组只是同一个 QVI 的候选计算/认证，不得换成 RL、固定价差/TTL/手数/现金百分比或单独库存投票器。
- 单写者、精确整数 atoms、所有订单/请求/资源合并可达界、真实 WAL durable-before-send、Fencing/UNKNOWN、独立 watchdog/deadman/核账和撤险不可削弱。撤单请求 ≠ 撤单确认；无挂单 ≠ 无仓位；Shadow 成功 ≠ Real 已获资金授权。
- 统计学习使用真实公共/私有因果数据；公共预测合格 ≠ 真实 Own Fill / markout / 退出的行动条件资格。缺历史/规则/误差/权限在新增风险上 **Unknown / NotVerified → 拒绝**，但合法安全撤险和核账必须继续。
- 不引入 CI/GitHub Actions、第三交易 crate、策略 Backtest、Paper、虚拟撮合/Fill/PnL、第二 WAL/订单簿/经济策略。允许必要的手工 Rust 编译、真实协议/账务/WAL 定向检查、Mathematica 核心理论研究和真实 Linux hard no-send Shadow；未执行者一律写 NotVerified。

## 开工与合并

每次只做当前轮的一个端到端能力，列明输入、实际输出和谁消费它。先核对 main 与已有 Draft；局部修复可以提交，但不单独宣告生产能力完成。A/B 不跨写；共享文档由集成者维护。

PR 写明 base/被测 SHA、ModelRelease/配置、支持域与域外反例、同 K/π/T/g/风险/请求身份、执行的检查与原始证据、剩余缺口及对恢复、保护与截止时间的影响。允许最小确定性概率/区间反例、账务与 WAL 检查；未执行不得写 PASS。不因警告直接删代码，先核调用、迁移和证明用途。

## 生成元接口

`JointGeneratorOnPotential` 的签名与返回类型以 [Core 定义](crates/mm-core/src/joint/belief_qvi.rs)为准。该点证书不覆盖邻域、首达、退出或实际策略价值；`Ok(None)` 和错误都不能据以新增风险。变更单位、状态身份或失效语义时，按 A/B 交接规则更新消费者与数学验收。

# Agent 协作规则

先读[配置与证据真值账](docs/CONFIG_AND_EVIDENCE_TRUTH.md)和[双核心实施合同](docs/DUAL_CORE_IMPLEMENTATION_PLAN.md)，再读[最终设计](docs/FINAL_SYSTEM_DESIGN.md)、[交付路线](docs/IMPLEMENTATION_ROADMAP.md)和[实施状态](docs/IMPLEMENTATION_STATUS.md)。实现与删改分别核对[数学假设](docs/MATHEMATICAL_ASSUMPTIONS.md)和[迁移清单](docs/CLEANUP_AND_MIGRATION.md)。发布、恢复和授权以[运行手册](docs/OPERATIONS.md)为入口。

## 生产和数学红线

- **共用两个 Rust crates，但目标为两个计算进程**：Trader/Learner 可为两个独立二进制，不增加第二套交易数学或账务。`mm-core` 唯一持有真实 Canonical/Joint Kernel、QR-Marked Hawkes、Joint Bayesian b(Z,Θ)、净财富 Bellman/QVI、风险/账务、WAL 和订单 FSM；`exchange-connectors` 只负责真实 Binance 观察与协议/账户/请求预算/传输/服务。只有真实无发送 Shadow 与**另外取得明确用户及交易所许可的** Real 两种交易模式；Recorder、离线构建、Watchdog、Query 不是独立经济策略。
- **一个固定绝对经济终点 T 和真实处置 g**，完全考虑在途订单、未通知成交、费用/Funding、延迟/失联/退出失败与授权资源。真实账户的有符号 Maker 费率和 Taker 费率必须与当前合同一致，财富核按每笔成交的流动性身份计费；主动成交限另外授权的减险/处置。收益目标为**可清算期望净财富**，成交量仅 KPI；不能保证盈利。
- **保留 Hawkes+Bayesian+QVI，不新建第二策略。** Residual、Coupled Advantage、GeneratorOnPotential、Policy Bounds、结构化合法价量分组只是同一个 QVI 的候选计算/认证，不得换成 RL、固定价差/TTL/手数/现金百分比或单独库存投票器。
- 单写者、精确整数 atoms、所有订单/请求/资源合并可达界、真实 WAL durable-before-send、Fencing/UNKNOWN、独立 watchdog/deadman/核账和撤险不可削弱。撤单请求 ≠ 撤单确认；无挂单 ≠ 无仓位；Shadow 成功 ≠ Real 已获资金授权。
- 统计学习使用真实公共/私有因果数据；公共预测合格 ≠ 真实 Own Fill / markout / 退出的行动条件资格。缺历史/规则/误差/权限在新增风险上 **Unknown / NotVerified → 拒绝**，但合法安全撤险和核账必须继续。
- 不引入 CI/GitHub Actions、第三交易策略 crate、策略 Backtest、Paper、虚拟撮合/Fill/PnL、第二交易 WAL/订单簿/经济策略。**允许从两个现有 crates 编译两个进程，并保留独立 watchdog**。允许必要的手工 Rust 编译、真实协议/账务/WAL 定向检查、Mathematica 核心理论研究和真实 Linux hard no-send Shadow；未执行者一律写 NotVerified。

## 开工与合并

当前用户要求所有 Agent 共用 `/Users/jackyzhang/Desktop/high freq/binance-usdc-mm` 的 `main`。实现、编译、历史核查均在该目录进行，提交后同步同一个远端 main。旧文档中的分支与 worktree 开工流程已由此要求覆盖。Agent B 的当前职责包含 QVI、财富、风险、授权消费端及必要的 Core/WAL 反馈路径。并发写入须保留对方更新，提交前检查暂存内容。

每次只做当前轮的一个端到端能力，列明输入、实际输出和谁消费它。先核对 main 与已有 Draft；局部修复可以提交，但不单独宣告生产能力完成。A/B 不跨写；共享文档由集成者维护。

PR 写明 base/被测 SHA、ModelRelease/配置、支持域与域外反例、同 K/π/T/g/风险/请求身份、执行的检查与原始证据、剩余缺口及对恢复、保护与截止时间的影响。允许最小确定性概率/区间反例、账务与 WAL 检查；未执行不得写 PASS。不因警告直接删代码，先核调用、迁移和证明用途。

## 双核 Agent 分工和合同

D0 冻结共同模型/后验/授权/WAL 合同；D1 Runtime/Storage 负责真正的常驻 Learner、只读游标和故障隔离；D2 Learning Data 负责紧凑证据/增量统计及预热；D3 Joint Model 保留同事件物理核、有效支持与误差；D4 Solver 交付已验证可复用 continuation 和局部 QVI；D5 Core/Runtime 实现重过滤、原子激活和恢复；D6 Economics 处理真实 signed Maker 费率、Funding、退出与硬风控；D7 Integration 取得目标 Linux 真 Shadow；D8 另获授权取得真实自身订单经济标签。详细输入、验收与依赖见[双核心实施合同](docs/DUAL_CORE_IMPLEMENTATION_PLAN.md)。历史证据保留冻结 SHA；编译通过不等于目标机已验收。

## 交付职责

Core 交接决策前状态、候选与可执行基准、财富差、误差单位和命令前缀。连接器交接真实来源、尝试、成交、删失、费用和证据水位。共享文档由集成者沿同一账户、Release 和库存周期复核。**最终目标**：完整生命周期、持久消费游标、预热/参数估计与 continuation 编译进入独立常驻无发送的 Learning Core；Trader 留最小候选校验/水位追平和 WAL 原子激活。**现状**：已有独立常驻 `learner-evidence` WAL 消费/持久恢复与候选评分代码，同时保留部分 Trader 服务内协调、独立短命 `model-build`；尚无目标 Linux 的 cgroup/ACL/OOM 和完整后验→QVI 验收。`mm-mkconfig.py --lifecycle` 不得使用 PLACEHOLDER 资金/库存、`joint.reduce=null` 或不一致的 T；形式上可解析、历史 NLL 重算与缓存命中不是完整经济模型资格。离线工具仍用于独立核验；Learner 不改 Core 状态、不发单。热路径只更新状态和动作；模型的安装、退役和替换只经单写者的 WAL 事件，Worker 不改 Core 状态、不发单。每项新增数学研究写明消费它的行动、真实预测指标或硬安全不变量。

## JointKernel 的局部数值接口

版本 `joint-generator-on-potential-v1`。A 在 `mm-core/src/joint/belief_qvi.rs` 实现，求解器通过下列只读接口消费，按 #56 留存独立复核证据。

```rust
pub trait JointGeneratorOnPotential {
    fn generator_on_potential(
        &self,
        state: &JointPosterior,
        flow: &str,
        potential: &dyn Fn(&JointPosterior) -> Result<Option<JointPotentialAtState>>,
    ) -> Result<Option<JointGeneratorEvaluation>>;
}
```

`JointPotentialAtState { value, time_derivative }` 使用向外舍入的 `Interval`。回调输入是同一 K 下的本地信息状态，估值以增量财富计、以秒为时间单位，回调必须对历史累计财富、诊断时间戳与去重日志不变。输出 `JointGeneratorEvaluation { kernel_version, reward_rate, potential_rate, residual_rate }`，依次为 \(r\)、\(\partial_t H+G^aH\)、其和，各以模型货币单位每秒计。返回值只约束传入的状态/流，不外推到邻域。调用者应额外绑定候选版本、固定 T/g、授权、状态域及终端/冲量/域外误差；该速率接口本身不认证首次越界、退出或策略优势。`Ok(None)` 表示状态/流或候选证据不受支持，`Err` 表示输入无效、核不一致或区间计算失败。证书消费者在两种情况下均不得据此添加风险。首版允许有限、全观察、状态坐标无连续运动的同核域；连续扩散和隐藏交付须有独立证明后扩展。

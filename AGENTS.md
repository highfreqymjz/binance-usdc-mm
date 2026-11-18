# Agent 协作规则：一个经济目标、一份当前合同

> **执行入口（先后顺序）：** [最终设计](docs/FINAL_SYSTEM_DESIGN.md) §1–§20（经济/数学/权限）→ [Certified QVI 交付路线](docs/CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md)（当前依赖和 DoD）→ [独占文件所有权](docs/AGENT_IMPLEMENTATION_PLAN.md) → [单一当前实施状态](docs/IMPLEMENTATION_STATUS.md)。总控 [#107](https://github.com/highfreqymjz/binance-usdc-mm/issues/107)。代码核对审查基线 `4c17feb`（2026-11-18，#191 已合并）；**任何 Agent 开工必须重新读取最新 main，旧 SHA 不能冒充最新事实。**

## 生产和数学红线

- **只有两个 Rust crates**：`mm-core` 唯一持有真实 Canonical/Joint Kernel、QR-Marked Hawkes、Joint Bayesian b(Z,Θ)、净财富 Bellman/QVI、风险/账务、WAL 和订单 FSM；`exchange-connectors` 只负责真实 Binance 观察与协议/账户/请求预算/传输/服务。只有真实无发送 Shadow 与**另外取得明确用户及交易所许可的** Real 两种交易模式；Recorder、离线构建、Watchdog、Query 不是独立经济策略。
- **一个固定绝对经济终点 T 和真实处置 g**，完全考虑在途订单、未通知成交、费用/Funding、延迟/失联/退出失败与授权资源。普通新增风险仅在实际账户合法且 Maker=0、Post-only 的合同下申请资格；主动成交限另外授权的减险/处置。收益目标为**可清算期望净财富**，成交量仅 KPI；不能保证盈利。
- **保留 Hawkes+Bayesian+QVI，不新建第二策略。** Residual、Coupled Advantage、GeneratorOnPotential、Policy Bounds、结构化合法价量分组只是同一个 QVI 的候选计算/认证，不得换成 RL、固定价差/TTL/手数/现金百分比或单独库存投票器。
- 单写者、精确整数 atoms、所有订单/请求/资源合并可达界、真实 WAL durable-before-send、Fencing/UNKNOWN、独立 watchdog/deadman/核账和撤险不可削弱。撤单请求 ≠ 撤单确认；无挂单 ≠ 无仓位；Shadow 成功 ≠ Real 已获资金授权。
- 统计学习使用真实公共/私有因果数据；公共预测合格 ≠ 真实 Own Fill / markout / 退出的行动条件资格。缺历史/规则/误差/权限在新增风险上 **Unknown / NotVerified → 拒绝**，但合法安全撤险和核账必须继续。
- 不引入 CI/GitHub Actions、第三交易 crate、策略 Backtest、Paper、虚拟撮合/Fill/PnL、第二 WAL/订单簿/经济策略。允许必要的手工 Rust 编译、真实协议/账务/WAL 定向检查、Mathematica 核心理论研究和真实 Linux hard no-send Shadow；未执行者一律写 NotVerified。

## 当前必须优先解决，不得按旧 PR 描述重做

- 已有 #180 Full/Restricted 共享稀疏图、#184 anytime **价值界**、#182 动态资本 `q_min·2^k` **候选**、#188 模板域/完整动作域分离、#189 完全 flat 安全零值及**有条件的即刻 g 候选下界**；#191 改进计算截止错误位置并暴露真实 posterior 分支容量问题。**这些不是完整连续首达/Residual/合法全域/未来路径风险/真实 Maker 正优势证明。**
- 四项 P0：BudgetLeaf/窗口尾必须覆盖到 T/g 的真实路径风险；#189 即刻 g 在 t<T 的权限与同一 π_a 风险；服务器请求记账时间范围和未来额度对 `U_safe` 的上界方向；#189 每候选可能重复解 g 的有证状态缓存/计算截止。#191 分支超过 `maximum_branches` 时必须保留真实未通知事件和概率，不能加常数或删分支伪造计算成功。
- `risk_actions_qualified()` 当前仍拒绝普通新增风险；实现真正的同核经济/统计/数值/风险资格后才能按支持域改资格逻辑，**禁止改成 true**。

## 唯一 Agent 工作规则

1. 每个文件同一时间只有 [Owner 表](docs/AGENT_IMPLEMENTATION_PLAN.md)指定的一个 Agent 写。跨模块 API 先由 #107 冻结输入、输出、单位、版本、错误与失效语义，再由 Owner 各自在自己文件实现；任何 Agent 不得擅自改另一个 Owner 文件。
2. 由 #107 负责总控、Issue 合同、PR/合并顺序、README/设计/状态/数学文档一致性。#56 负责独立证明、反例与审计，不能替代码 Owner 擅自重构。数学原语 #96/#58 与验证求解 #110 可以通过冻结接口并行；重大共享 schema 改变串行合并。
3. 一次 PR 清楚写出：base/latest main SHA、文件 Owner、实际代码差异、同 K/Value/Posterior/T/g/RiskMandate/Request 身份、模型支持域、定理假设和反例、已跑检查与原始证据、仍为 Unknown/NotVerified 的内容、对发送/WAL/保护/时延的影响及相应路线图 DoD。**不要声称编译/数学/东京 Shadow 已验证，除非本 PR 在相应 SHA/环境实际完成。**
4. 不以 PR 合并、测试数量、性能估计或仿真 PnL 关闭生产 Issue；全部 §16 硬门还须真实来源证据与另外授权。历史 PR 与 docs/evidence 仅是带 SHA 的历史材料，不能产生当前待办或 PASS。修复任何错误优先写反例、证明义务和同源修复路径，不掩盖为 Unknown=false。
5. 清理冗余前先证明无人调用/无需迁移，保留生产与研究必要数据及事故证据。已有共享 Artifact/cache、#180 共享图、#181 watermark 均不得重复实现；优化需有最新真实热点和严格版本化 state key。

## 4. #107 冻结的 JointKernel → 认证接口

版本 `joint-generator-on-potential-v1`。#96 在 `mm-core/src/joint/belief_qvi.rs` 实现，#110 通过下列只读接口消费，#56 独立验证。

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

## 6. Owner PR 与 #107 串行验收

#54 交付实际发送预算和保护路径，#108 交付官方时钟及有效期，#109 交付单写者 no-send Shadow 与可定位的诊断，#111 交付同一 SHA 的来源、延迟和资源证据。PR 按本文件工作规则第 3 条逐字段交付，由 #107 依赖顺序集成，并按最终设计 §16 在集成 SHA 上验收。缺少实际环境或数据的验收项记录为 NotVerified。

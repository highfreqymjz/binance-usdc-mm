# 当前实施状态与验收证据（单一有效状态页）

> **源码审查基线：main `4c17feb700bee5e7f8ee118b7adc583940c34e3a`（2026-11-18 UTC，PR #191 已合并）**。本页只回答**已经在代码中、尚未完成、已量测/未量测**三个问题，不重述历史实现日志，也不授予交易权限。下一次更新必须读取更新后的 main SHA。经济/数学和权限目标以 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md) 为准；实施顺序和每一条 DoD 以 [CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md](CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md) 为准；12 个开放 Issue 由 [Agent 计划](AGENT_IMPLEMENTATION_PLAN.md) 统一管理。

## 1. 本次统一结论

**普通新增风险 Real：BLOCKED。** `mm-core/src/joint/qvi_runtime.rs::risk_actions_qualified()` 当前对包含普通新增风险的 Release 仍拒绝资格；这是有意的 fail-closed 保护，不能改为 `true`。Shadow 有真实市场与联合后验/决策能力，但 **没有该 SHA 在完整可比配置下 Receive→Proposal P99.9≤5ms、Peak RSS 和持续运行稳定性的可核验报告**；也没有完成普通 Maker 所需的真实自身订单统计、连续算子/路径风险及 T/g 失败结局认证。

### 源码中已有——禁止重新造轮子

| 组件 | 当前能够确认的代码与已合并 PR | 不代表的结论 |
|---|---|---|
| 单一生产内核 | 两 crate `mm-core` / `exchange-connectors`；统一 Canonical/精确 atoms/WAL/FSM，独立 Watchdog 和 Shadow/授权 Real 路径 | 未核对的新账户/发行版本不能自动实盘 |
| 联合模型 | QR-Marked Hawkes、参数索引记忆、Joint Bayesian 与同 K 的等待/观察/执行模型；`wealth.rs` 自融资奖励 | 参数/Own Fill 未全部识别；连续首达总误差未认证 |
| QVI 图 | #180 Full/Restricted **共享稀疏图**；#184 anytime 停时使用严格但可能非常宽的**价值**包络 | 不能证明未来全部路径风险，也未证明 300Hz/正经济优势 |
| 根数值范围 | #166–#168 continuation bound；#175 宽根 Q；#188 将 `template_scope_upper` 与**未知**的全合法 `scope_gap` 分开 | 模板上界不界住模板外合法价量 |
| #189 条件比较 | 完全 resolved-flat 及零财富闭包的 `V_safe=0`；已带数值误差的某干预动作`r+J_g(S')−ε_g` 候选下界 | **不等于**真正 Keep/Cancel 共同随机性耦合、Residual verifier；立即 g 的 t<T 权限及同策略风险仍要独立验证 |
| 动态数量 | #182 从合法规则、资本与 mark 构造 `q_min·2^k` 候选 | 不是整数 [q_min,q_max] 完整量域，更非全合法动作域最优 |
| 请求额度 | #187/#188/#189 与随后 `e0db931` 更新每命令成本、请求轴/schema、真实 root 每类成本准入 | QVI 仍用零宽服务器时间，未来无 refill 的安全策略值不能作完整上界 |
| 真实流诊断 | #177/#178 改缓存指纹热路径；#179 修 WS 在途帧无消息竞态；#181 修 consumed 无界增长和计算截止；#185 分离事件/决策/Proposal/Send/Fill 速率 | 旧东京有因果崩溃/状态爆炸，不能迁移旧性能结论 |
| 最新诊断 #191 | `ComputeDeadline` 错误带来源调用位置；learning-store 错误不再每圈刷日志；PR 作者报告东京 Shadow 正在运行且手工 `cargo check` 通过 | **不是**持续稳定、完整 QVI proposal P99.9、RSS、合法 Real 的验收证据；还定位到 posterior 超 `maximum_branches=64` 的真实瓶颈 |

### 仍然 OPEN 的必需功能

| 优先级 | 负责人 | 未闭合且不得误报完成的内容 |
|---|---|---|
| P0 | #110 / #58 / #56 | `BudgetLeaf`、W<T 和早停未展开的**未来风险到固定 T/g**；当前节点 Clear 不代表未来路径 Clear |
| P0 | #110 / #58 / #56 | #189 立即运行 g 在 t<T 时的真实账户/减仓/请求授权、所有随机后继、数值误差和**同一候选续行策略**的路径风险 |
| P0 | #54 / #108 / #110 | 根部服务器记账时间保守区间、RequestBudget 保护额度；不 refill 只能给受限策略内逼近，不可低估全部安全策略的 `U_safe` |
| P0 性能 | #110 / #96 | #189 候选循环 `disposal_value→solve_sparse` 可能重复开子图；证明正确 state-key 后缓存/复用，保留真实错误界 |
| 数学主线 | #96 / #110 / #56 / #58 | 真实 JointKernel 上的 observable generator、带条件的自融资期望约减、有证 weak first-arrival、Residual 上下界 `L_π,U_safe`、Hawkes/扩散/失联尾误差 |
| 完整优化 | #110 / #96 | 全合法整数组合价量/层数/命令 DAG/复核 δ 动作组覆盖及 `U(G)`；统计模型未支持的动作须 Unknown |
| 真实风险/统计 | #96 / #58 / #111 | 动作条件真实 Own Fill / Partial / 主动删失 / 费用 / Markout / T/g；随机首次越界、强平/ADL、失败/失联/UNKNOWN 处置 |
| 真实计算 | #96 / #109 / #110 / #111 | 最新东京 Shadow #191 定位到 `belief_qvi:3902` 后验分支超过 `maximum_branches=64`；须在不丢真实 pending 事件/扩散概率的前提下用可证表示/尾界或声明 Unknown。不能直接增大上限并宣布解决 |
| 发布/实测 | #109 / #111 / #112 / #54 / #108 | 最新冻结 SHA 同一完整 Release 的 no-send Shadow、分阶段 P99.9、Peak RSS/backlog、WAL/UNKNOWN/Watchdog/真实账户事实；授权前不测试 Real 资金 |

**数值语义：** `V_safe=0` 只在完全 flat、无未决命令/claims 且安全可达模式财富恒零闭包成立；`r+J_g(S')−ε_g` 只是一条**经证明可实施**续行策略的下界，不能用另一条 QVI 贪婪策略的路径风险证书替它背书。`local_error=None` 意味着该算子尚未取得严格误差证明，而不是误差为零。`template_scope_upper` 不得赋给 `scope_gap`。

## 2. Schema/事实状态与复核

源码实际可读的标识：`engine.rs::STATE_VERSION=27`；联合 `belief_qvi.rs` release law schema 检查为 4；`release_builder.rs` builder 版本字符串包含 `builder-v13`。其它 Release/Action Evidence schema 必须由构建 owner **在所部署的确切二进制**上核对，不能从历史 markdown 数字推导为当前常量。WAL/Checkpoint 不允许根据版本名称自动假设相容；旧证据/订单的真实承诺和已使用资源不可回滚。

**目标机事实：** 先前东京 2 vCPU / 约 1.9 GiB，10 秒/60 秒窗口均曾出现超过 20 万稀疏状态，`verify-release` 与 Shadow 并行曾耗尽内存；这些是此前提交的诊断，不是本次最新发布的容量结论。#191 作者报告 Shadow 已在跑，但未提供足以关闭 P99.9/RSS/稳定性门的完整结果。

## 3. 证据分级与统一关闭规则

- **CodeMerged**：GitHub main 存在源码；**不表示数学证明或真实运行通过**。
- **ProvenUnderAssumptions**：定理前提、原 K/策略/数据域、证明和外推边界逐项可核；某假设未证仍为 Unknown。
- **NumericallyCertified**：有向外区间、浮点/终端/生成元/尾部误差、状态与动作域身份；点估计或网格收敛实验不是严格证书。
- **StatisticallySupported**：真实时间外行动条件数据、删失与参数不确定性支持域；公共 Hawkes log-score 不能证明自己的被动 Fill 盈利。
- **LinuxMeasured**：与提交/配置/Release 完全一致的原始目标机数据；旧 SSH 能连接或旧 Recorder P99 不算新完整 Shadow。
- **NotVerified/Unknown**：未测、没证明、域外、权限/账户未到位。未知阻止普通新增风险但不取消既有风险保护职责。

所有 #54、#55、#56、#58、#91、#96、#107–#112 保持 OPEN，直到其真实 DoD 与最终设计 §16 的整体验收均达到。不得依赖合并 PR、文档或 GitHub Issue 本身授予账户/资金/真实交易权限。用户需要另外批准账户、产品、动作、资本/最大损失、绝对 T、退出 g、保护操作并遵守交易所许可。

## 4. 历史证据（只读，不复写为当前 PASS）

历史实现、版本、源统计和目标机诊断按其原 SHA 留在 [docs/evidence/](evidence/) 下；[2026-11-15 集成审查](INTEGRATION_REVIEW_20261115.md) 也是历史快照，[2026-11-16 联合通知记录](JOINT_NOTIFICATION_IMPLEMENTATION.md) 属于当时模型语义说明。**这些文件不得当作最新 main 的编译、数学或实盘合格证。**

- [历史 Linux 只读核查](evidence/2026-11-16-linux-live-readonly-followup.md) / [目标机审计](evidence/2026-11-16-target-audit.md)
- [旧版发行验证](evidence/2026-11-16-linux-release-check.md) / [原始数值检查](evidence/2026-11-16-implementation-checks.md)
- [有限首达与清理记录](evidence/2026-11-17-first-arrival-and-legacy-cleanup.md)

新的实际结果应由 Owner 建立**另一个带提交 SHA 和运行时刻的证据记录**并更新本页，不改写既有事件证据。

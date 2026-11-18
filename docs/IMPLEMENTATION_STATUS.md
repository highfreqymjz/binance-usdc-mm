# 当前实施状态与验收证据（单一有效状态页）

> **源码审查基线：main `6dbd01b692241f1855b02f788b36799677a74f1a`（2026-11-18，本轮改动基线）**。本页只回答**已经在代码中、尚未完成、已量测/未量测**三个问题，不重述历史实现日志，也不授予交易权限。下一次更新必须读取更新后的 main SHA。经济/数学和权限目标以 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md) 为准；实施顺序和每一条 DoD 以 [CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md](CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md) 为准；12 个开放 Issue 由 [Agent 计划](AGENT_IMPLEMENTATION_PLAN.md) 统一管理。

## 1. 本次统一结论

**普通新增风险 Real：BLOCKED。** `mm-core/src/joint/qvi_runtime.rs::risk_actions_qualified()` 当前对包含普通新增风险的 Release 仍拒绝资格；这是有意的 fail-closed 保护，不能改为 `true`。Shadow 有真实市场与联合后验/决策能力，但 **没有该 SHA 在完整可比配置下 Receive→Proposal P99.9≤5ms、Peak RSS 和持续运行稳定性的可核验报告**；也没有完成普通 Maker 所需的真实自身订单统计、连续算子/路径风险及 T/g 失败结局认证。

### 源码中已有——禁止重新造轮子

| 组件 | 当前能够确认的代码与已合并 PR | 不代表的结论 |
|---|---|---|
| 单一生产内核 | 两 crate `mm-core` / `exchange-connectors`；统一 Canonical/精确 atoms/WAL/FSM，独立 Watchdog 和 Shadow/授权 Real 路径 | 未核对的新账户/发行版本不能自动实盘 |
| 联合模型 | QR-Marked Hawkes、参数索引记忆、Joint Bayesian 与同 K 的等待/观察/执行模型；`wealth.rs` 自融资奖励 | 参数/Own Fill 未全部识别；连续首达总误差未认证 |
| QVI 图 | #180 Full/Restricted **共享稀疏图**；#184 anytime 停时使用严格但可能非常宽的**价值**包络 | 不能证明未来全部路径风险，也未证明 300Hz/正经济优势 |
| 根数值范围 | #166–#168 continuation bound；#175 宽根 Q；#188 将 `template_scope_upper` 与**未知**的全合法 `scope_gap` 分开 | 模板上界不界住模板外合法价量 |
| #189 条件比较 | 完全结清的 flat 零财富闭包可得 `V_safe=0`；#193 移除早期处置下界 | Keep/Cancel 的共同随机性耦合和 Residual verifier 仍待证 |
| 动态数量 | #182 从合法规则、资本与 mark 构造 `q_min·2^k` 候选 | 不是整数 [q_min,q_max] 完整量域，更非全合法动作域最优 |
| 请求额度 | #187/#188/#189 与随后 `e0db931` 更新每命令成本、请求轴/schema、真实 root 每类成本准入 | 本地使用有来源的服务器区间；完整未来可用额度及安全策略上界仍待认证 |
| 真实流诊断 | #177/#178 改缓存指纹热路径；#179 修 WS 在途帧无消息竞态；#181 修 consumed 无界增长和计算截止；#185 分离事件/决策/Proposal/Send/Fill 速率 | 旧东京有因果崩溃/状态爆炸，不能迁移旧性能结论 |
| 最新报告 #193 | 自仿射 Hawkes 衰减用精确积分；移除早期处置门控。PR 报告东京 m12 约 5 秒超过 1,024 分支 | 再组合的有限稀疏后验本地实现可复核；真实混合扩散容量、连续误差和完整运行指标尚待验收 |

**本轮本地验证。** 本轮按要求未运行或新增测试，未执行目标机部署或 Shadow。离线工作区默认及全 feature 编译通过，离线学习报告的 feature 门控已修复。旧 WAL 的缺字段兼容解析已移除，旧 checkpoint 和 WAL 不提供兼容迁移，当前格式的恢复尚未验证。

**本轮增量。** 事件重置可证明完全决定观测载荷时允许相应条件更新，一般 Binance 舍入及异步连续观测仍缺测量合同。空仓闭合域在线上下界已接入 rooted window 决策报告，仅对身份及后验匹配、无命令的持有流等待动作提供下界；该界不证明新增风险优势。真实 Own Fill 归档和导出收紧时钟、连接覆盖、成熟标记及账务证据，尚未用真实账户数据端到端核验。

**本轮实现边界。** 连续条件律扩展到受限的多轴高斯精确端点，生产 Binance 观测缺少该测量合同，随机坐标仍拒绝域外输入。确定性空仓等待的有限首达证明扩展到时钟推进子域。有限闭合模型的安全流重优化上界接入 rooted window，尚未覆盖命令、资源恢复或全部合法安全策略。逐仓权益缺少可信双侧界时保持 Unknown。后验归一化使用补偿求和，但截断尾部和完整浮点误差尚无严格界。完整未来路径风险、一般可执行策略下界、真实 Own Fill 和生产续行认证仍未完成。决策报告变化可能使旧 WAL 的 proposal 重算指纹不匹配，当前格式的恢复尚待实测。

### #91 代码路径收敛（2026-11-18/19，分支 `cleanup/91-single-online-joint-path`）

按 #mm-status 的清理审计执行，不保留兼容路径：

| 项 | 结果 | 证据状态 |
|---|---|---|
| 默认构建 | 默认、no-default、offline-tools、`exchange-offline`、`--workspace --tests` 五种配置 `cargo check` 无错误、无警告 | 本机 cargo check；未运行测试 |
| 唯一在线 Joint 路径 | `JointRuntime.rooted_window` 必填；Alpha continuation（求解器、文件、安装缓存、尾部求解）删除 | 同上 |
| Dense | `ValueRepresentation`、dense 值/受限值/门控值/far-horizon、网格求解器、发布误差估计删除；`ArtifactData.joint` 必填；非联合证据路径（`ContinuousEvidence`、`Frame.continuous`、`InformationModel`）删除 | 同上 |
| 研究代码 | 未被消费的 stationary first-arrival 只在测试构建；被拒绝的 continuation bound 推导和未接线的 held-flow closure 用带理由的 `#[expect(dead_code)]` 保留，一旦接线构建即报错提醒 | 同上 |
| 旧市场模型与重复统计出口 | 全仓库无非测试引用的旧项已删（清单见该提交说明）；安全/恢复/待接线数学项保留 | 引用关系由脚本核对 |
| 热路径 | 每帧重复的模型律校验、点模型克隆、事件全表扫描、目录重建改为每实例一次 | 东京 WAL 本地重放：每帧约 4.5 ms 降到约 0.65 ms（之后又去掉一次目录重建，未单独重测） |
| 后验表示（#96） | 条件高斯坐标、保矩合并、未通知公开事件的泊松测度（MATHEMATICAL_ACCEPTANCE §19） | ProvenUnderAssumptions，待 #56；近似项为 Unknown |

相对 main 净减约 1.2 万行。旧 release JSON 与旧 Core WAL 不再兼容，需重新生成。

### 仍然 OPEN 的必需功能

| 优先级 | 负责人 | 未闭合且不得误报完成的内容 |
|---|---|---|
| P0 第一阻断 | #96 / #56 | 区分真正不同的后验支持与可合并历史。用同源条件分布/可验证误差处理前者；保持 1,024 来源报告和现有配置上限 |
| P0 | #110 / #58 / #56 | 本地拒绝缺少续行证书的 BudgetLeaf、W<T 和未结清尾部；一般首次越界、ADL 和失败处置仍待同策略认证 |
| P1 | #54 / #108 / #110 | 本地根准入和发送共用保守服务器时间；未来额度恢复下覆盖全部安全策略的上界仍待证明 |
| P1 性能 | #110 / #96 | #189 的逐候选早期处置子求解已移除，本地也移除了 W<T 处的提前处置求解；后续可按完整状态键研究终端共享 |
| 数学主线 | #96 / #110 / #56 / #58 | 真实 JointKernel 上的 observable generator、带条件的自融资期望约减、有证 weak first-arrival、Residual 上下界 `L_π,U_safe`、Hawkes/扩散/失联尾误差 |
| 首条严格正优势 | #110 / #56 | 本地比较和报告与动作覆盖解耦；真实 Release 的可执行策略下界与完整安全上界仍待取证 |
| 后续完整优化 | #110 / #96 | 全合法整数组合价量/层数/命令 DAG/复核 δ 动作组覆盖及 `U(G)`；统计模型未支持的动作须 Unknown |
| 真实风险/统计 | #96 / #58 / #111 | 动作条件真实 Own Fill / Partial / 主动删失 / 费用 / Markout / T/g；随机首次越界、强平/ADL、失败/失联/UNKNOWN 处置 |
| 发布/实测 | #109 / #111 / #112 / #54 / #108 | 最新冻结 SHA 同一完整 Release 的 no-send Shadow、分阶段 P99.9、Peak RSS/backlog、WAL/UNKNOWN/Watchdog/真实账户事实；授权前不测试 Real 资金 |

**数值语义：** `V_safe=0` 只在完全 flat、无未决命令/claims 且安全可达模式财富恒零闭包成立；`r+J_g(S')−ε_g` 只是一条**经证明可实施**续行策略的下界，不能用另一条 QVI 贪婪策略的路径风险证书替它背书。`local_error=None` 意味着该算子尚未取得严格误差证明，而不是误差为零。`template_scope_upper` 不得赋给 `scope_gap`。

## 2. Schema/事实状态与复核

源码实际可读的标识：`engine.rs::STATE_VERSION=27`；联合 `belief_qvi.rs` release law schema 检查为 4；`release_builder.rs` builder 版本字符串包含 `builder-v13`。其它 Release/Action Evidence schema 必须由构建 owner **在所部署的确切二进制**上核对，不能从历史 markdown 数字推导为当前常量。WAL/Checkpoint 不允许根据版本名称自动假设相容；旧证据/订单的真实承诺和已使用资源不可回滚。

**目标机事实：** 先前东京 2 vCPU / 约 1.9 GiB，10 秒/60 秒窗口均曾出现超过 20 万稀疏状态，`verify-release` 与 Shadow 并行曾耗尽内存；这些是此前提交的诊断，不是本次最新发布的容量结论。#193 报告了 m12 的容量失败。此轮本地修改未执行或部署 Shadow。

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

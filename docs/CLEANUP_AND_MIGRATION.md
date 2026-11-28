# 源码迁移与清理边界

[最终设计](FINAL_SYSTEM_DESIGN.md)定义生产合同，[实现状态](IMPLEMENTATION_STATUS.md)记录源码进展和证据。本页记录已有 ControlSnapshot 迁移的源码落点、已删除的入口及仍需交接的持久状态。当前需按最终设计 §5.1、§8.3、§9 切换并验收共享条件成交矩、库存生成元、报价曲面、Economic Diff 及经济有效域。下文的已接通记录以原迁移基线为准。

| 顺序 | 生产迁移 |
|---|---|
| 公共市场 | 已接通：单一接收时钟、解析 Hawkes 记忆、公共 Learner 的预热/在线递推/前瞻评分与晋升、`public-committed.json` 发布、Trader 侧 `MarketState` 的记忆推进、协变量刷新、覆盖降级与重形成。公共拟合、前瞻评分和检查点已保存批次证据。局部核复用空批次概率。多事件非空批次的联合后继待接通。 |
| 自身执行 | 已接通：`ExecutionBelief` 低维条件信念、同价 FIFO 降维、执行律由真实尝试/确认/成交/终态识别。已删除：BirthClock 多事件展开、完整物理队列模拟、延迟公共通知状态、逐 lot 预枚举。 |
| 核与奖励 | 已接通：`control::kernel` 一步转移行（标记 Hawkes 首达、触价迁移、复核与 Funding 截断）与唯一奖励向量 `(ΔV^M, ΔΠ, ΔR^run, Δc)`。已删除：通用 CME/FSP、通用 Bellman 算子、固定期限续行图、精确扩散端点条件化及其误差账本。 |
| 控制 | 已接通：控制 Learner 的局部续值证据、约束窗口与模型/快照原子发布；Trader 的主动集、一步向量值、按有限期局部证据进行区间排序、决策证书、`apply_decision` 复核与 Core 发送复验。已删除：市场分箱、库存格、队列类别、全状态嵌入链、Howard 求解器、终端时间层、求解缓存、`ranked_maker_action`、`expected_wealth::evaluate`、`qualified_improvement`、`belief_qvi`、`qvi_runtime`、`relative_value`、动作证据 v15、根比较报告、经济求值协议 v3 及其 Unix socket、发布构建器与校准器、`economic_limits`。 |
| 学习与运行 | 已接通：`learner-evidence` 同进程双工作器、`control-learner-v3.json.gz` 检查点、`retention-v3.json` 留存确认、`core_checkpoint` 两处水位、Core 事件 `InstallModel`/`RetireModel`/`InstallControl`/`Decision`/`MarketRecovered`。已删除：`ModelRelease` 格式 46、提案恢复 v87、学习窗口交接、`learner-fit-public-input.json`、`own_orders` 与 `upgrade` 生命周期策略。 |
| 验收 | 待取得账户 Shadow 的完整决策链证据、Real 识别和经营资格证据。 |

2026 年 11 月 28 日设计细化（§4 深度/成交重叠、§6 结构成交危险率修正、当时设计中的局部续值包络与终端处置、归一化乘子与 OperatingConstraintInfeasible、§11 识别信息增益与记忆复用、§12 调度与异步 WAL、§14.1 自成交与资本收益）的落地：执行信念对成交与深度共用潜在服务量（覆盖深度给出区间，无覆盖为未知，公共成交不重复扣减）；公共聚合成交数量质量守恒，私有服务比例只作用于同价 FIFO 成交支持；删除成交格倾斜和跨档耗尽推断；快照 schema 11 发布局部向量证据及有效域；乘子按 Proj_D(λ + ηe/√(v+ε)) 更新并记录饱和，饱和且持续违反时暂停当前策略的经营资格，满足恢复条件后重新评估。净利润是唯一经营目标，成交额只用于诊断和同分排序，利润权重调节已删除；识别模式下主动集为最小合法量 Post，按成交参数扰动产生的可分辨预测差异选择；退役 epoch 的 Hawkes 记忆在指数基底、标记映射与通道身份一致时随下一模型复用；主动集拒绝跨越自身对手单的价位，经营报告剔除自成交并给出单位时间资本收益；增险 Attempt 通过异步 Core WAL 回执后复验，持久化期间暂停检查点、学习发布、归档和状态输出。BTCUSDT 参考特征已通过独立行情事实接入，前瞻消融和资源占用待取证。预持久化保护计划复用与过载时同档最终状态合并仍待接通。

切换前停止新增风险并核清真实活动订单、持仓、未决命令、账务和学习水位。Core 116、schema 13 模型、schema 12 快照和当前控制 Learner 检查点只读取当前格式。切换前封存旧发布及检查点，并交接 WAL 水位、执行样本和约束窗口到当前格式。核清及建立当前格式的可恢复状态之前，保留仍承载真实义务的 WAL、账本及统计。真实事实的崩溃恢复使用当前格式的持久增量。

## 接管及退出条件

| 顺序 | 接管及退出条件 |
|---|---|
| 1. 事实与保护 | 权威事实、独立保护与发送围栏已接通；恢复后核对同一账本、未结义务及围栏。增险异步 WAL 回执和发送前复验已接通，积压背压仍待接入。 |
| 2. 局部市场与执行 | 真实连续观测、共享服务量、低维私有修正（δ 收缩）与执行删失已接通；公共拟合和评分已使用批次观测律，局部预测使用相同空批次概率。BTCUSDT 参考特征通过前瞻消融评价，非空批次的联合后继待接通。 |
| 3. 经济求值 | 同一奖励、主动集、有界慢环、低维有限期续值已接通；数值误差与预算按验收核对。 |
| 4. 发布及清理 | ControlSnapshot 已贯通持久发布、恢复、Trader 求值与发送复验；旧长期图、逐动作经济资格、后台逐决策求值及重复 Artifact 已退出。 |
| 5. Shadow 和识别 | 待通过目标机、数据、发送围栏及恢复核对，再由独立授权取得自身执行证据。 |
| 6. 持续经营 | 待用真实净利润、执行质量和资源证据取得经营放行，并按同一合同持续校准。 |

每段接管后清理其已被替换的入口、类型、配置和报告。旧格式证据按原身份核对。

## 生产入口

Core（`mm-core`）：`engine.rs` 持有权威账本、订单、命令、模型、市场状态、执行信念、控制快照与最近决策；`control/` 为控制路径（`interval`、`model`、`reward`、`market`、`execution`、`fill`、`kernel`、`snapshot`、`select`）；`joint/` 保留公共 Hawkes（`hawkes`、`fitting`、`online`、`numeric`、`statistics`）、命令类型 `control` 与身份工具 `controller`；`risk.rs` 的 `RiskMandate` 携带 `operating` 与 `identification` 授权；`status.rs` 发布模型/快照身份、资格、乘子与最近决策摘要。

连接器（`exchange-connectors`）：`session.rs` 把事实送入 Core 并在触发点调用 `Engine::decide`；`daemon.rs` 主循环、生命周期 tick、决策日志与状态发布；`model_lifecycle.rs` 读取 Learner 发布并安装；`model_lifecycle/learner.rs` 控制 Learner；`model_lifecycle/public_learner.rs` 公共 Learner；`learning_window.rs` 公共收据准入；`learning_store.rs` 自身订单学习记录；`operating_report.rs` 只读经营期报告；`driver.rs`、`auto_recovery.rs`、`watchdog.rs` 执行、核账与保护。

部署（`deploy/`）：`mm-mkconfig.py` 生成公共 Shadow 配置（`core.mandate.operating`、`--lifecycle` + `--evaluation-expires-ns`、`--public-learning`）；`mm-check-shadow.py` 按决策计数与快照状态观察；`mm-report.py` 汇总运行目录；`mm-real-run` 要求 `model_lifecycle.learner_directory` 与经营或识别授权；`mm-release-manifest.py` 核对授权终点在启动许可内。

## 持久格式切换

线上切换目标为只读取当前格式。旧文件用于封存、交易所事实核对及必要的统计交接。缺少锚点、精确账务字段或消费水位时，先从可核验的原始证据完成交接，再启用相应消费者。

控制 Learner 检查点使用 `control-learner-v21` 绑定，保存命令竞态证据、带交易所时钟区间和同切面订单后继的命令成交标签、未成熟的在簿成交标签、暴露记录及联合校准充分统计。发现合同身份不匹配时拒绝启动。公共 Learner 检查点使用 `public-market-checkpoint-v16` 绑定。

Shadow 逐次诊断使用受保留预算约束的 `runlog`，旧 `decisions/` 目录按原运行身份封存。Learner、自身证据和经营期报告统一使用带 WAL 帧书签的读取接口。Trader 写 Core 检查点时校验学习证据已提交至同一 WAL 切面并比对待成熟标签。Core 从当前学习锚点恢复时在写者锁内认证锚定帧并只应用后缀。

经营期 Core WAL 的独立交接使用 [handoff-core-audit](OPERATIONS.md#经营切换与当班核对)。释放本机原始副本前，离线命令认证归档与首条保留记录的连续性，检查两个 Learner 的留存水位，并复用生产学习恢复核对持久水位及待成熟标签。

已封口事故可归档到活动目录下的 `archive/`。实例迁移时交接活动事故、已归档证据及对应的 WAL 核账范围。归档步骤见[部署说明](../deploy/README.md#归档已封口事故)。

[Execution.tla](../verification/tla/Execution.tla) 保留为独立的发送安全规约。它描述 WAL 持久化前后的发送许可和 watchdog 接管，部署服务无运行依赖，TLC 结果仍待取证。

## 交接顺序

1. 固定公共观测、授权期、真实成交身份和恢复水位。Trader 持久化事实，Learner 按相同身份和连续水位消费，保留充分统计及待成熟标签。
2. 账户 Shadow 取得官方费率与保证金事实，验证控制 Learner 的快照发布、Trader 的主动集评价与证书复核，记录有效排序比例和 Unknown 原因。
3. 按独立识别授权取得真实最小合法量 Post 的尝试、确认、成交与终态，使执行律达到识别样本数。
4. 快照资格四项成立后，按[验收](MATHEMATICAL_ACCEPTANCE.md)的 Real Operating 条件在完整经营窗口报告净利润率、合格 Maker 名义成交率、资源与延迟。

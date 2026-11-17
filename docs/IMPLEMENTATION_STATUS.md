# 实施状态与证据分级（2026-11-16）

唯一目标规范为 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)；文件所有权见 [AGENT_IMPLEMENTATION_PLAN.md](AGENT_IMPLEMENTATION_PLAN.md)，总控 #107。本页记录当前实现和已取得证据，不改变设计，不授予真实账户交易权限。

## 1. 代码身份与交付结论

- 审查基线 HEAD 为 5ca348292f7e6221bcb4f99f0a3462f71316572f，提交说明为 merge: integrate PR145 mathematical and causal observation fixes。#145 的既有修复已进入本地集成基线；不能继续写成全部未合并。
- 已推送实现包含 `53f24463…`、`0e17025f6c067d1fceb894925a70e5422197e45e` 与 `84dcc9b0813eb115edcdcf2b2089af2876a822bb`。`a5b16861386cf20fb267ef496309a934820e0322` 已推送；后续连续演化接线与条件区间核心见 [本批核验](evidence/2026-11-16-hybrid-cell-checks.md)。此前将生产 JointContinuation 迁移为同核 guarded alpha family，证据见 [联合信念求值记录](evidence/2026-11-16-alpha-family-checks.md)。#107 仍 OPEN；PR #145 仍 OPEN/CONFLICTING；本地集成不表示该远端 PR 已合并。统一交付仍在草稿 PR #146。
- **最终设计 §16 尚未全部闭合。** 联合核、固定 T/g、有限可计算续值、事实/账务/恢复和发布保护已实质改进；连续域、未来统计/动作支持、完整路径风险、一般退出以及最新目标机与经济证据仍有明确缺口。
- 已推送 `5047844` 修复连续演化接线；随后 Artifact 派生缓存改为父对象私有、任意可变借用统一失效，证据见 [缓存核验](evidence/2026-11-16-artifact-cache-checks.md)。
- 当前普通新增风险仍被真实资格检查拒绝。ModelUnavailable 是对缺失证据的正确处置，不能被计作“整个生产系统已完成”。
- 同一 alpha family 已加入有限存储表示的可选守恒区间界，并接入 Full/Restricted/Gated 与固定 g；该界不替代连续过程总误差。七 θ 浮点重建反例已由显式完整 ThetaMeasure 和精确二进制乘积和比较修复；连续问题总误差仍待完成。删除无调用旧 CTMC 后端及零引用 Dependencies，保留实际动作域。详见 [有限界与退役核验](evidence/2026-11-16-finite-alpha-bounds.md)。

- 真实来源训练升级 dataset v3：原始包、source/clock/coverage、当包观测掩码与有来源的初始快照；先验时间不可静默平移。长期报告从原 Core WAL 重算并核对归档截止和全内容 SHA，零预测样本不报告已验证。详见 [来源与学习核验](evidence/2026-11-16-source-learning-checks.md)。这修复证据真实性，不等于真实未来经济资格。


- 本轮联合表示迁移：完整 θ 质量、逐命令 DAG/隐藏生效、实际激活优先级、独立订单/命令价格与路径资源。删除 θ×双侧生效位、共享阶梯定价假设和本地 prepare/send 指数等待；本地执行事实由 Core 状态驱动。来源掩码与确定性已知时钟分开，静默/私有通知不凭空观察新行情。详见 [本轮集成记录](evidence/2026-11-16-command-path-integration.md)。该批仍在集成，不能把源码存在视为全部验收。
- 本轮继续接入改单因果终态：`ReceiptOutcome` 显式区分 Accepted、Rejected、AmendCancelled；取消确认保留旧订单 generation/价格，缺失逐笔成交继续作为债务等待核实；Connector 学习证据按原命令回执身份和原接收时间归档。State schema 升至 25，Action evidence 格式升至 v3；由旧固定输入经 Rust State 反序列化和 checkpoint 编码器生成新的 `state-v25.ckpt`，没有保留旧回执解码兼容。Core 仍有联合取消路径用例失败，Connector 接线待全树编译和测试。
- 最新只读差距审计再次确认：有限 alpha chart 不等于一般连续时间/价格/资源域 evaluator；Catalog 仍不证明全部合法整组价量/档位/管理动作覆盖；路径风险当前仅在特定可证明连续段给出 enclosure；真实自有订单的动作条件未来经济统计不足以资格普通新增风险。对应候选外 scope gap、joint_path_risk、joint_statistical_scope 保持 Unknown，禁止新增风险是正确拒绝行为而非完成证据。旧 `Catalog.gaps`、`SideState.gap_ticks`、`Price.behind_slot` 仍需先查完身份/投影/导出调用再迁移删除。
- 旧 Dense observed 拟合不能给 Joint Program 打分或铸造 `market:observed_program` 资格；移除零调用的 Session 测试安装旁路，所有配置安装走同一 admit。

## 2. 当前代码能力与剩余验收

| 模块 | 当前实现 | 尚需证据或实现 |
|---|---|---|
| 产品边界 | 两个 crate：mm-core、exchange-connectors；Shadow/Real；独立 watchdog、离线工具与只读状态 | 完整最新 Linux 运行验收，辅助命令不是第三策略模式 |
| 因果观察 | Session 即时提交 EvidenceApplied；删除 Held/Frozen 等经济等待队列；真实事实与 joint posterior 同 WAL 事务 | 任意连续观测和一般缺失历史的受认证过滤域 |
| 联合模型 | JointPosterior 保留隐藏物理库存/订单/通知、θ 记忆；public/private/no-message/reconciliation 同 K | 通知、队列、动作影响、参数支持的真实统计识别与统一误差 |
| 财富 | 同路径 Fill/费用/官方 Mark 增量；连续原子用物理分支库存；编译和安装核对货币单位 | 全路径首次越界、强平/ADL、极端跳跃与失联结局 |
| QVI | 同 K 未归一化观察算子；不可变 guarded alpha family；固定物理 chart 内任意后验质量及零支持面求值；V/Ŵ/Û 共享域，未来节点重查合法性；固定 T 后同 g；有限存储表示在精确守恒及整域 guard 条件下有可选区间界 | 任意连续 t/X/r 求值与误差、真实连续观察密度、完整动作域及候选外差；上游算子构造和真实过程总误差尚未证明 |
| 固定 T/g | 删除滚动经济时钟；同 K 固定 g 有限处置图；有限平稳闭合 tail 保留正 survival；授权 g 身份核对 | 一般多分支/pending/连续状态退出；真实可执行处置及失败分支统计界 |
| 减险 IOC | 显式 law 支持部分/全部/拒绝 outcome、更优成交价、Fill 同批终态及早到终态；缺失逐笔成交形成待核账 claim，不预记财富 | 并发 IOC、一般多新 Fill 报文、缺口重发律、真实参数资格及目标账户执行证据 |
| 恢复/替换 | retained 统计与实际账务分别保存；显式 reactivate/refilter/原子替换；风险资源不重置；正的终态查询与首次私有通知分离，查询绑定真实持久尝试时刻 | 任意缺失历史/表示改变可迁移的证书；目标机断电/UNKNOWN 实测 |
| 动态事实 | 官方规则/费用/账户/逐仓配置/限额等带来源和失效；未知保持未知 | 获授权账户的持续实际核验，不能由 fixture 推断 |
| 长期学习 | 冻结决策预测、生命周期、真实 Fill/费用/成熟 mark、独立持久学习记录 | 真实自身样本及 action-conditioned 未来经济合同；诊断 summary 不授予风险 |
| 执行/保护 | WAL durable-before-send、UNKNOWN、fencing、dead-man、普通/适用 Algo 撤单及核账 | 最新目标 Linux 及获授权账户的真实全链路保护/恢复 |
| 发布 | 不可变 Linux manifest、完整文件/ELF 身份、配置/账户/市场/退出授权绑定、原子安装/回滚 | 对应架构/ABI 的实际构建和服务器验证；源码 shell 检查不等于部署 |

risk_actions_qualified 不再把样本 hash、样本数、50–50 评分或历史已实现损失当成未来统一保证。普通风险动作没有实质 future-economics verifier 时不获资格。joint_continuous_domain/joint_statistical_scope/joint_path_risk 反映实际缺少的能力；不能删标签或硬编码 true。

## 3. Schema 与兼容性

当前工作树迁移为 State schema 25 / Release schema 11 / Joint law schema 4 / builder v11；同版本 checkpoint fixture 使用真实 State 编码、解码及摘要一致性核验，包含显式 ReceiptOutcome 与决策误差报告。旧 schema 明确拒绝，不手改版本号、不默认补零、不恢复永久兼容壳。保留原 WAL/资金证据；旧数据迁移须因果重过滤或有界相容证明。

State22 曾引入 Intent.attempted_ns、confirmed_completions 和 pending.queried；Reconciliation 支持终态，State25 fixture 由校验旧 fixture 内容后经正式 Rust State decode/encode/digest 生成；旧 fixture 不再有运行时代码兼容。固定历史状态缺 attempt 时间则显式 null，查询不能凭创建时间放行。

时间合同新增必填 `Artifact/Program.time_origin_ns`，以整数差投影模型时间，最大 offset `2^52 ns`；绝对授权 `expires_ns` 保持整数。`Delivered.received_ns` 保留真实观察时刻；恢复/重过滤保持原安装谱系的固定原点。训练 dataset v3 和生成/拟合输入必须提供同一原点，不能从已经失去纳秒精度的旧绝对浮点秒恢复。该上限属于显式数值支持域，超出拒绝，不能滚动原点延长 T。

Joint 与 Dense 是不同的 ValueRepresentation；生产 Release 要求 Joint。clock 滚动映射已从当前 runtime 删除。新的 alpha family 安装核验重新生成实际边/合法动作/终端；数据字段私有且仅提供只读访问，反序列化后必须再验。固定物理 chart 内后验质量变化不重新编译整个 T；一般连续 t/X/r 变化仍未覆盖，不能据此宣称完整在线连续域。

## 4. 已执行检查与不能外推的范围

本页只收录总控/owner 实际回报；最终统一记录仍须补最终 SHA 与完整命令：

- 本批 alpha/State23 检查与剩余范围见 [联合信念求值记录](evidence/2026-11-16-alpha-family-checks.md)。先前提交的检查记录如下，不能自动算作新源码全部已验证。

- State22 查询恢复检查见 [查询与持久时钟](evidence/2026-11-16-query-recovery-checks.md)：联合通知29/29、Core46/46、runtime17/17、Session8/8、查询时钟2/2、学习7/7、safe_exit12/12、全目标离线编译通过。无真实订单授权或完整模型资格。

- State21/早到终态/保守舍入/完整候选的本轮检查见 [终态与数值核验](evidence/2026-11-16-terminal-numerics-checks.md)：Core 45/45、联合通知26/26、稳定性3/3、Hawkes5/5、稀疏Bellman9/9、runtime17/17、候选2/2、safe_exit12/12、Session7/7、学习报告7/7、校准4/4；最终 all-targets check、fmt 和 diff check 通过。下面是前一提交的历史检查，不能替代本轮记录。

- 固定时间原点迁移后的最终定向检查：联合通知 23/23、runtime 17/17、状态安全 4/4、Core 学习 14/14、财富 21/21、Session 恢复 7/7、学习报告 7/7、safe_exit 12/12 均通过。旧浮点时间兼容检查已删除，财富组数量由23变为21；新的 epoch/整数 duration/截止检查在联合通知与 runtime 组覆盖。稀疏 Bellman 8/8 此前通过，其源码随后未再改动。
- 最新 whole-tree `cargo check --workspace --all-targets --features offline-tools --locked --offline` 已通过；本机为 Darwin arm64 / rustc 1.99.1。精确命令和适用边界见 [本轮检查记录](evidence/2026-11-16-implementation-checks.md)。这不是目标 Linux 运行证据。
- 保护/执行安全定向检查 44 项、授权 18 项、发布清单 12 项、mandate schema 2 项、配置生成固定输入 25 项已有通过记录；没有运行 CI 或交易仿真。
- 最新目标机 `ubuntu@13.114.88.41` 已成功只读访问。当前运行旧代码 `7a101e15…`，没有 ModelRelease，实际状态包含 `public_ingress_overload` 和 `reconciliation_required`，不能计作完整 QVI Shadow。身份、资源和样本计数见 [目标机审计](evidence/2026-11-16-target-audit.md)。
- 目标实例 2 vCPU/约 1.86 GiB RAM/无 swap。`a5b1686…`（State23/Release10）的两份不可变 Linux 二进制已构建并通过目标机 manifest、ABI 和 `--help` 加载；详见 [Linux 记录](evidence/2026-11-16-linux-release-check.md)。未切换服务；这不覆盖后续连续演化改动，也不是完整 QVI Shadow。现有检查点 State15，不能直接用新 schema 恢复。
- 未运行 CI、策略模拟器、数值 Oracle、真实下单或未经批准的故障注入。数学推导、有限输入检查、真实统计和账户经济表现分别验收。

## 5. 下一步关闭条件

1. 连续过滤/价值 evaluator、法定动作边界、时间/状态域和局部到全局误差形成可重算证书。
2. 统一 K 下的路径风险及一般处置失败/延迟/通知结局建模，连接真实执行 g 和独立授权身份。
3. 冻结按时间顺序的真实预测/自身订单证据；识别完整动作条件未来 law，证明支持内置信范围及支持外差。
4. 最终源码/schema/fixture 串行检查后提交；用精确 Rust 工具链在匹配架构/ABI 的 Linux 构建不可变 release。
5. 在已确认目标机验证最新无发送 Shadow、P99.9/峰值资源、WAL/恢复/保护。Real 账户、交易对、资金/损失/动作和 T/g 必须另外明确批准。

## 6. 历史目标机记录：仅限 2026-11-15

以下来自既有记录，保留以便复现；没有在本轮重新验证，不能用于新 joint 模型或当前部署资格。

- 东京 Lightsail：2 核 / 1.9 GB。历史 mm-install.sh --no-build 与 preflight 记录 chrony 偏移 2 µs、WAL 19,034 records/s、commit p99 10.4 ms。
- binance-SOLUSDC 为无 ModelRelease 的 public Shadow；报告 ModelUnavailable: no ModelRelease configured、failures: 0、clean_shutdown: true，没有 QVI Proposal。
- 当时修复公开快照判定和 RepairTorn 恢复路径；公开流 5 分钟内单连接、无重连，启动曾有 snapshot bridge missing。
- latency_session_apply p50 0.13 ms、p99 4.2 ms；这是没有模型时的局部处理延迟，**不是 Receive→Proposal P99.9**。
- 历史存储约 10 GB/天，上限配置约 36 GB；不代表当前长期学习/完整模型的磁盘或资源需求。

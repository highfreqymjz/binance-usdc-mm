# 数学验收：条件命题、历史核验与证明义务

> **阅读规则：** §1–§15 包含 2026-11-16/17 带来源的数学与数值核验快照，其中的“当时已实现/最新编译”仅对其记录 SHA 有效。§16 命题 Z/C 是严格依赖前提的局部结果，命题 C 的当前生产适用性仍是 Unknown；本页记录证据，不给研发设置前置审批。当前代码/运行状态请以 [IMPLEMENTATION_STATUS](IMPLEMENTATION_STATUS.md) 和 [路线图](CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md) 为准，不能拿历史编译日志充当最新实现的 Pass。

本轮复核的对象是线上实际执行的 π：策略/回退身份、Lπ、完整 U_safe、同策略风险到固定 T/g 必须对齐。以下点证书或条件定理不能单独关闭一轮。

## 1. 身份、边界与结论

- 唯一规范：FINAL_SYSTEM_DESIGN.md §3–7、§14.3、§16、§19；文件所有权见[交接表](AGENT_IMPLEMENTATION_PLAN.md)。
- 审查起点 HEAD：**5ca3482**（merge: integrate PR145 mathematical and causal observation fixes）。新增实现已提交为 `53f24463dedef6b3818e8eb177c54a4949211080`，基线 SHA 不能单独代表下述全部实现。
- 本记录由源码 owner 整合；Cargo 由总控串行执行。§11 只收录已回报的实际检查，并明确早期检查不覆盖最新改动。未运行 CI、策略回放、虚拟成交、数值 Oracle 或真实交易。
- ProvenUnderAssumptions：仅下面列明前提下的数学推导；NumericallyChecked：须有实际数值执行记录；StatisticallySupported：须有真实冻结预测及成熟观察；其余 Unknown。源码审阅不自动升级证据等级。

**结论：单一联合核、固定 T/g 可计算表示和有限吸收续值已有实质实现，完整 §16 仍未闭合。** 同 K 有限处置图及平稳有限 tail 的可重算证明只认证所声明有限模型；一般连续域/局部积分、全路径风险、未来统计支持和一般真实处置仍无完整界。保留 None 并禁止新增风险是正确拒绝行为，不等于取得生产资格。最新目标 Linux 尾延迟、保护及经济净收益为 NotVerified。

以 Rust 模块和函数定位为准，避免并行集成中的行号漂移。A1–D2 是既有 audit 标签：最终设计没有逐字定义所有旧标签；下文对有源码标签的项目沿用，对 C2 使用设计对应义务，不声称还原了未提供的原始评审文本。

## 2. M1：参数记忆与无消息后验

### 2.1 推导

假设隐藏状态是有限 CTMC，行生成元 A 的 off-diagonal 非负、行和为零，给定动作与当前本地信息的消息危险率为 λ_i。无消息未归一化行向量 w 满足：

~~~text
w' = w A − w diag(λ)
s = Σ_i w_i,  s' = −Σ_i w_i λ_i
p_i = w_i/s
p_i' = Σ_j p_j A_ji + p_i(λ̄−λ_i),  λ̄=Σ_i p_i λ_i
~~~

商法则给出最后一式。A、λ 必须来自**同一动作条件物理/消息核**；不能将同一无消息 survival 同时计入两个 likelihood。延迟成交可先改变隐藏仓位，再进入待交付队列；未收到通知不等于没有成交。

参数索引指数记忆为：

~~~text
H_jk^(θ)(t)=Σ_{n:type=j} β_k(θ) g_j(mark_n) exp(−β_k(θ)(t−t_n))
dH_jk^(θ)/dt=−β_k(θ)H_jk^(θ),  jump=β_k(θ)g_j(mark)
~~~

改变 β、事件通道顺序或 g 的尺度会改变坐标含义。反例：一秒前一个 g=1 事件在 β=1、β=2 下的记忆分别为 e^-1、2e^-2；相同维数和旧数值不证明可迁移。

### 2.2 实现与边界

- joint/hawkes.rs：MemoryBasis::{of,matches}、Memory::{validate,advance,excite,history_rate_error} 绑定参数记忆含义；未知历史的强度误差不自动变成财富误差。
- joint/belief_qvi.rs：Model::flows 同时生成隐藏流入/流出和 survival drift；survive_with_log_likelihood 使用同一 flow，拒绝未给实际观测路径的连续观测扩散。
- Model::{joint_silent_step,joint_survive,condition_joint} 保留隐藏物理分支、待通知及 phase；source/epoch/sequence 重复只消费一次，冲突重复拒绝，未知 source gap 不允许解释为无消息。
- joint_silent_step 是具有正性步长条件的一阶 sub-Markov 步；joint_survive 返回 error=None。正性/归一化不构成连续过滤误差上界；Propagation::tolerance 字段存在也不意味着该路径已提供认证误差。

状态：上述商法则/指数记忆为 ProvenUnderAssumptions；真实通知律、长期漂移/参数支持、重过滤与传播数值界 Unknown。既有定向源码：different_beta_memories_and_silence_use_the_same_generator、restored_memory_refuses_a_different_decay_or_mark_basis、missing_history_bound_matches_the_same_events_under_one_basis；本审计未执行。

## 3. M2 / C1：Hawkes 支配、非爆炸及计数

假设整个认证动作/状态域内 0≤μ_e(X)≤μ̄_e<∞、0≤g≤1，核非负且可预测，存在点态支配核 φ̄，其积分 B̄ 次临界，初始记忆的未来累计激发有限。

若正向量 v 满足 B̄v≤cv、c<1，则加权最大范数下 ||B̄||_v≤c，故 ρ(B̄)<1，Σ_n B̄^n 收敛。用有界 baseline 移民和初始残余激发为根构造支配簇；有限区间 h 的根事件期望向量 a≤μ̄h+r_initial，按 child-row/parent-column 约定：

~~~text
E[N_vector(h)] ≤ (I−B̄)^−1 (μ̄h+r_initial).
~~~

有限期望排除了区间内无穷事件的正概率。这是**支配构造、正确完整支持及可积初始条件下**的结论；完整本地复核流还包括 timer、通知和其他外源事件，必须另行计数。

次临界不保证逐路径即时强度被固定常数界住，也不证明耦合盘口/价格/库存过程平稳。不同 β 的模型各自积分次临界，不等于任意切换有一个次临界点态 envelope：max 与积分不能随意交换。

源码：Parameters::baseline 使用 cap*sigmoid；Memory::excite 使用 q/(q+mark_scale)；Parameters::validate、validate_ensemble 调用 numeric::stability_certificate，后者返回正 witness 与 Collatz–Wielandt 比值。validate_ensemble 按不同 β 分别汇总支配系数；失败只表示未认证，不证明爆炸。

状态：完整假设下 ProvenUnderAssumptions。当前实现对非负核积分系数、支配核汇总、矩阵与正 witness 的乘积及 Collatz–Wielandt 比值向上包络，对 1−margin 向下包络；保留精确零，正下溢不抹零，溢出拒绝。正 witness 不必是精确 Perron 向量。固定反例每行 [1−2^-52,2^-54,2^-54,2^-54,2^-54] 的真实行和为 1，普通顺序浮点和却小于 1；当前认证拒绝该临界矩阵。此包络只针对输入 binary64 定义的系数，不界定真实参数识别误差；真实全动作覆盖和整个联合过程平稳性 Unknown。拟合 likelihood 改善不是这些命题或盈利的证明。

## 4. M3 / D1：跨期资源、CVaR 与首次越界

剩余资源按 r'=r−c 传递，未来策略必须服从剩余约束；不能每次复核、重启或模型切换恢复为初始额度。非负 supermartingale 资源及由终端资源支配的损失，在适用停止/可积条件下可给期望风险界，不等于逐路径零损失。

belief_qvi::Model::flows 检查资源漂移加跳跃生成元不正、拒绝资源轴 common diffusion；check_terminal_risk 与 RiskBudget 限制终端。engine::State::apply_inner 持久累计方向敞口时间并锁存**本机已观测**的 margin/最大损失触发；这不能提前知道未通知的物理强平时间。

静态 CVaR_α(L)=inf_η[η+(1−α)^−1 E(L−η)+] 的 t=0 预承诺，与递归条件风险不同。固定初始 η 并增加累计损失状态可表示预承诺问题；η_t=η_0−L_t 本身不证明未来任意重优化时间一致。当前被审风险/合同未因本任务额外加 CVaR 网格，符合未授权不扩语义。

反例：区间首尾 margin buffer 为 +1，中间为 −1，两端安全不能证明路径安全；无连续模量/跳跃界时，单纯加密采样也会漏掉采样点间越界。

状态：资源递推为 ProvenUnderAssumptions；连续/隐藏 crossing、极端跳跃、强平/ADL/失联及退出 reserve 的可靠性 Unknown。builder 的 fill-cost budget 没覆盖全部中途 mark 风险，Core 本机锁存保护不能填补模型缺口。

## 5. M4：随机复核与候选内外误差

令 C(S)⊆A_adm(S)，同一固定 T/g 下条件算子误差为 ε(S,a)。共同可实施域、可积停止和终端误差条件下，条件期望及望远镜相消给：

~~~text
B(S) ≤ sup_π E_π[Σ_{k<N_π(T)} ε(S_k,a_k)+ε_T(S_T)] + 其他已证明项。
~~~

有限向前无环可观察图上的递推 B_T=ε_T、B(S)=max_a[ε(S,a)+Σ_o p_o B(S_o)] 给最坏后续政策的期望累积界；每个 outcome 使用自己的 duration。只有独立证明完整复核流 sup_π E N_π(T)≤n̄，才能写 n̄εmax。非爆炸不是此 n̄ 的数值证书。

同一候选集合所有 Q 误差≤B、近似优化误差 η 时，三角不等式给候选内后悔界 2B+η；候选外最优差 εscope 单独证明，未知就保留 Unknown。

源码：

- qvi::{SparseInformationModel,solve_sparse,solve_sparse_domain,validate_sparse} 以完整可观察后验作节点，不能对隐藏物理分支各自最大化；按局部合法集合递推，不要求 V 凸。
- SparseBuilder/validate_sparse 用 local_error+Σp child.error；未知保持 None，零时冲量严格减少 rank，容量超限 COMPUTE_DEADLINE，不静默删除 lot/action/outcome。
- qvi::Gated 的 stencil 包含关系只证明离线计入的政策通过对应在线门，不是连续问题损失定理。
- ErrorSource::MultiEventStep 只认证同一有限网格链；GridRefinement/TimeStepHalving/OnlineStepHalving/Declared 不被 certifies_upper_bound 当作理论上界。
- 已删除未被生产使用的 joint/certificate.rs 及其独立旧算术测试：它仅检查证明 hash 格式就能返回 rigorous=true，不能承担资格验证。现有有限图递推和 cell_enclosure 条件界仍保留；后者明确不授予生产资格，实际核/策略/风险/动作覆盖证明仍须验证。

若在停止 τ 退出，仍需 J_exit(S_τ)≥Uhat(S_τ)−B_exit(S_τ) 及适用停止定理条件。residual ledger 的已记录代数残差不会生成未知退出下界。

状态：有限图递推/三角不等式 ProvenUnderAssumptions；连续到有限图积分、网格/压缩、冲量 timing、统计/结构及 scope 总界 Unknown。

## 6. M5 / A4：信念依赖可行域

等待回报0；回报1动作仅当 b≥1/2 合法，则 V(b)=1_{b≥1/2}。该值在阈值不连续、不全局 Lipschitz；取 b=0.4/0.6，中点 V(0.5)=1>0.5，违反凸性。线性可行性门不能移植固定动作集 POMDP 的凸性。

剪枝须在**同一实际合法域**上证明 Q upper/lower；跨资格门插值不可假设 Jensen/未证明 Lipschitz。有限稀疏节点直接保存合法集合避免该特定假设，但不证明节点以外价值/行动覆盖。

源码：qvi::{Gated,gate_margins,ValueFunction::decide,solve_sparse}；定向源码 hidden_physical_states_share_one_action_and_nonconvex_legal_sets_remain_local。本审计未执行。采样 cell margin 或加密差值仍不是连续误差上界。

## 7. A1–A4：算子、网格与固定时间

| 项目 | 推导/实现 | 边界 |
|---|---|---|
| A1 common factor | qvi::row 找所有 loaded coordinate 的共同网格点。率 r±=σ²/[h±(h++h−)]，一阶矩0、二阶矩σ²，协方差σ²uuᵀ | 网格节点且共同步长趋零时矩匹配；不自动给财富 value 误差 |
| A1 反例 | u=(1,1)，间距 h/2h，φ=(x−y)² 沿真方向恒0，off-mesh 插值却产生正生成元缺陷 | 非负权重不等于一致；无共同 level 实现拒绝 |
| A2 有限生成元/观察（旧后端证据已退役） | 原 ctmc::SparseGenerator::propagate 所实现的 uniformization：R=I+Q/ν，ν≥max退出率，exp(Qt)=exp(−νt)Σ(νt)^nR^n/n!，outside 显式吸收；该无调用后端现已删除，不再作为当前实现证据 | 公式在常系数有限 Q 下成立；Poisson 尾仅界同一矩阵级数，不界缺失状态/观察；当前生产证书仅适用下文 FiniteJointProof 的受限域 |
| A3 固定 T/远窗口 | qvi::rate_bounds 在相关节点 unsupported 时不发全域增长界；Artifact 验证终端 end 与绝对 expires | 时间齐次不允许每次重获 H；当前 runtime 已删除 Clock/decision_time 滚动映射；严格 schema 拒绝旧合同 |
| A4 gated/stop | stencil 包含关系、共同合法 action set、独立 exit_value 时间 | 仍需停止可积性和 J_exit 下界，不能把终点 G 无证明套到早停 |

原 ctmc::build_from_model 的 memory_variance_rate 及其三个后端专用检查（short_steps_keep_their_reward、overflowing_transitions_keep_their_known_jump_reward、hawkes_memory_decays_and_jumps_inside_the_chain）随无调用后端一并退役，不再作为当前生产实现的验收证据。数学限制仍适用：对 h 仿射函数一阶矩匹配不等于任意继续价值精确；Taylor 界需要适用函数族 Hessian 上界及截断/交叉项。正性不替代一致性、边界或比较原理。删除旧后端不证明其数学能力已在生产链路完整替代。

## 8. B1–B3 / C2–C3：执行、观察及识别

### B1 多档、多量与共享 sweep

parametric::{Catalog,SideState} 保存 lot/partial fill/slot/spacing/FSM；Market::event_branches 顺序消耗同一共享外部量。单事件 f=min(r,(v−A)+) 不能先用 E[A] 替 A：r=v=1，A 各半为0/2时真实 E[f]=1/2，代入 E[A]=1 得0。

结构化目录、sequential_modes 和稀疏图缓解枚举，不自动完成“全合法多档多量”。spacing 集合外、middle cancel/price amend 等未覆盖动作仍需 scope gap；容量不够须显式拒绝，不能降为一手冒充完成。目录须在合法 action/successor 下闭合。

### B2 单一隐藏成交—消息—账务路径

JointLaw/JointPosterior/PendingNotification 和 joint_public_emission/joint_private_emission/condition_joint 关联公开事件、隐藏物理成交和私有确认，支持模型内 public-first/private-first。Session 已删除 Held/Frozen 经济等待队列，Event::EvidenceApplied 同事务持久提交真实事实与联合 posterior。实际 Ledger 只按确认身份记账，不把概率当 Fill。历史 Reconciliation 与私有到达去重分别保存；空查询不是 no-fill，晚私有消息不结清所有先前 public trade。

JointKernel::wait_action 合并同一可观察 emission 后才作 Bellman 选择；逐隐藏分支最大化会给不可用的先知信息。aggTrade 范围不等于完整 L3；L2 净变化不识别真实队列/cancel ordering。时间离散、扩散 cubature、phase law、容量仍需数值/统计资格；无阻塞处理不等于数学闭合。

### B3 发送、生效、取消与通知

FlowSpec.hidden_rates 和 notification phase 区分 sent/effective/delivered；未知执行/cancel race 继续消耗共同可达风险。ACK 只提供对应消息事实。显式 joint.reduce 子域生成部分/全部/拒绝 IOC、执行价格偏移和 pending completion，最后 Fill 与终态同批按一次 arrival 标记概率处理；终态早于未交付 Fill/并发订单不在当前子域。指数/phase-type hazard、顺序和独立性是待检验模型假设，不是交易所保证。

### C2 参数支持、长期重过滤（设计 §7.2/§9.8/§19.4）

observed_training、training_export、release_calibration、Core ReplaceObservedModel/joint migration 保留因果证据与版本。固定参数网格只对其支持内定义后验，posterior 集中不证明支持外真值已被识别。β/网格/表示改变需全因果重过滤或有界迁移及相容同 T/g value；账户/Fill/费用/已用预算不得随模型回滚。

### C3 条件财富与前瞻评分

wealth::LinearWealth::transition_affine 使用 q_next*m_after−q_start*m_before−Σσfp−fees+cashflows，并核对 hidden inventory 与 Fill 一致。代入 q_next=q_start+Σσf 得：

~~~text
ΔW=q_start(m_after−m_before)+Σσf(m_after−p)−fees+cashflows。
~~~

这是同路径会计恒等式。JointMarkWealth 对每个连续 cubature 原子用实际 catalog 分支库存乘官方 Mark 增量；点跳跃已记的价格变化不重复计算，wealth_rate 仅为独立经营/资金现金流。Program::model_on 和 Engine::check_artifact_contract 核对实际 tick×lot 货币单位，禁止 hash 相同但换算错误。私有交付不再次产生财富；费用/资金费按真实唯一身份入账，markout 不再奖励或再扣毒性。

adverse_selection::table 的时间块标准误、prior 与留出分数不是 distribution-free 尾部定理；依赖块间/分布假设且须真实自有订单。hypothetical/public replay 数据不能成为生产动作证据。公共 likelihood 不识别 P(outcome|do(own quote))，还需动作反事实/规模、策略性删失、真实 propensity 和联合 Fill/price 检验。

状态：共同路径/会计代数有实现；真实动作覆盖、队列/通知/自有影响识别、前瞻经济支持 Unknown，Shadow 不能替代。

## 9. D2：固定 T/g 与有限吸收续值

### 9.1 同 K 的处置图

Joint 模型不再使用 edge_close_out_costs/failed_exit_ticks 作为 G_g。T 是经营授权绝对终点；JointExitContract 固定每个可观察模式选择的 g，T 后仍通过同一个 JointKernel::selected_action 生成物理/通知/财富/风险转移。先前的任意 affine terminal 不能覆盖该语义。

resolved 必须确认每个物理分支库存、订单槽位和稳定订单 key 均消失，所有 Fill 和 completion 交付已完整，无丢失债务；已实现的增量财富已在路径中记账，此时未来增量值为零。仅 inventory=0 或 Cancel 发出不够。

有限处置图走到 dispose_until=Tg。tail:null 时未 resolved 的 Tg 状态拒绝；tail 存在时 Tg 是有限图与相同固定 g 的后续递推边界，不是新的经营终点，也不是把余下概率截断为零。

### 9.2 可实现的平稳有限 tail 子域

JointExitTailContract 要求最大 states/outcomes/iterations 与正 absolute_tolerance。当前范围严格为：

- hidden_states=1，恰好一个质量为1的物理分支；known mode/coordinates/order keys 等于该物理分支。
- 无 pending、confirmed_fills、received_fills；无 Time feature、scheduled calendar law、nonlinear/Hawkes/age-hazard 扩展。
- 仅移除绝对 time、单分支加法 accrued_wealth 常数和已消费去重列表；保留所有坐标、身份、剩余风险资源。所选动作、viability 和未来增量不依赖被移除的加法财富/日历，这是平稳化的必要前提。
- 从实际边界逐节点生成全部正概率 outcome，零时间冲量严格减少 resource rank；每个状态与后继精确比较，不做坐标分箱、不截小概率。域不能闭合或超出容量时拒绝/ComputeDeadline。

因此这是真实实现的可计算子域，不是一般 Binance 多分支通知/连续价格/失联处置的完整解。

### 9.3 吸收与残差证明

令 P 是未 resolved 状态之间的有限非负转移矩阵，r 是同 K 的单步期望增量财富，resolved 边界未来增量为0。先用反向可达性检查每个节点都能到达 resolved；存在不可吸收封闭类则明确拒绝。随后以有向舍入计算某 N 和 q<1，使 ||P^N||∞≤q，并计算：

~~~text
C ≥ (Σ_{k=0}^{N−1} ||P^k||∞) / (1−q)
||(I−P)^−1||∞ ≤ C
δ ≥ ||vhat − r − P vhat||∞
||vhat − v||∞ ≤ C δ
~~~

求解器用 Bellman 迭代；验证器从相同 K 重建全部边/完整域，重新检查吸收界和区间残差，而非相信存储 scalar/hash。概率归一化区间、乘加与残差使用 next_up/next_down；非有限中间结果拒绝。未在迭代预算内证明收缩或残差达标返回 ComputeDeadline。正的 survival 仍留在递推，不条件化为“最终已成功”。

该有限链证书仍只界定生成数值 K 的残差；不能将 finite_error 单独当成总经济误差。当前新增 FiniteJointProof 从同一 K 提取真实有限生成元 q_ij、点跳财富及现金率，检查全部 flow 的闭合、无连续运动及常系数前提，并以 uniformization 认证固定 g 的吸收时间 Eτ。对满足此域的 held-flow 步，局部误差加入 B(exp(2Λh)−1−2Λh)+(3C+J)Λh² 以及实际浮点 K 的差异；尾部使用连续生成元的 Poisson 残差 ||c+Qv+jump||∞ Eτ。故该子域的 SparseTerminal.error 可为有重算依据的 Some。反例检查中 Euler tail 值 −1.8 与真实 CTMC 值 −2 的约 0.2 差被界住，不再冒充 1e−9。一般连续、隐态、pending、插值、统计及路径风险仍未知。

### 9.4 授权与真实执行

approved_exit_policy_identity 绑定绝对 T/Tg、tail 开关、固定规则、实际所选 flow/intervention/执行模板、相关 event/transport、catalog、delivery、mark_wealth、风险与货币合同。求解容量和数值容差不改变该政策身份。Core 安装/替换核对资金委托的 exit_policy；身份相同只表示合同相同，不证明真实账户授权或将来执行成功。

g 的一般 pending/Unknown、丢失通知、退出失败/延期、API 中断、强平/ADL 和资金费结局仍需支持和上下界。当前 finite tail 不覆盖的状态不能删除。真实账户能否在期限内实现 g 与数值有限链认证分别验收。

## 11. 实际检查记录

| 检查 | 已取得结果与范围 |
|---|---|
| 本地 Git/源码审阅 | 基线 5ca3482 已集成 #145；新增实现与确切代码 SHA 单独记录，不把基线 SHA 当作最终交付 |
| 最新编译 | 总控在固定原点与State20 fixture集成后执行 whole-tree all-targets/offline-tools 检查通过；Darwin arm64 / rustc 1.99.1，不是 Linux 运行证据 |
| 总控/owner 定向不变量 | 固定原点后：joint 23/23、runtime 17/17、status 4/4、wealth 21/21、learning 14/14、Session recovery 7/7、学习报告7/7、safe_exit12/12；sparse 8/8通过后源码未再变更。精确命令见本轮检查记录 |
| 本轮新增 tail/批准 g/财富检查 | 最新 runtime_invariants/wealth 组已通过；Session recovery 的旧 fixture 已修正，7项全部通过；实际账户/全模型仍不因此获得资格 |
| 格式检查 | owner 对代码 rustfmt 与限定 git diff --check 通过；不等于编译/数学证明 |
| 部署文件检查 | 部署 owner 回报 manifest 固定文件完整性12项通过；不执行伪 ELF、不安装/调用交易所 |
| 目标服务器 | ubuntu@13.114.88.41 只读访问成功；旧代码无 ModelRelease、行情积压。见目标机审计，不是新模型的运行验收 |
| Mathematica/Wolfram | 先前只读盘点未发现所查标准路径入口；未运行或生成机器证明 |
| 最新 Linux/账户/经济证据 | NotVerified；本轮没有真实交易授权或真实发送 |

新增定向源码包括 recurrent_tail_keeps_positive_survival_mass_and_rechecks_absorption、recurrent_tail_is_bound_to_unresolved_fixed_disposal_boundary、approved_exit_identity_binds_economics_without_solver_settings。它们覆盖相同 K 的2状态取消待定有限链、正 survival、值/吸收证书篡改、未闭合边界及政策身份。固定输入不变量不是交易所仿真、统计证书或资金收益。

准确命令、最终实现提交、schema/fixture 和未执行项见 [本轮检查记录](evidence/2026-11-16-implementation-checks.md)。

## 同核 alpha family 实现记录（2026-11-16 本地日期）

生产继续价值现以同一未归一化观察矩阵计算当前信念下的共同策略，删除精确种子质量查表依赖。固定 chart 内任意质量、非凸合法域和零支持面通过动态 guard 处理；T 后继续合同规定的 g。实际代码、反例与检查见 [alpha family 记录](evidence/2026-11-16-alpha-family-checks.md)。这没有给出任意连续 t/X/r 的近似误差，也没有把局部系数误差自动升级为跨 guard 的全局证书；新求值器上下界保持 Unknown。

## 14. 窗口继续价值：历史推导

[U1–U4 的原始推导和当时的实测说明](https://github.com/highfreqymjz/binance-usdc-mm/blob/006c9ec/docs/MATHEMATICAL_ACCEPTANCE.md)仅作研究溯源，不代表当前运行时启用了该上界。

## 15. 区间 Bellman：不依赖价值连续性的有限算子误差证书（#110 A，2026-11-17）

记号：rooted window 在 [t, W] 上求解，W 之后接 §14 的末端区间。每个等待动作 a 在状态 s 产生精确的首达转移测度 P_a(s, ·)，它定义在（事件时刻、观测、后验后继）上，是非负测度，总质量为 1，奖励为 c_a(s, ·)。数值求解器用网格 m 上的有限测度 P̂_a(s, ·) 代替它。

**定义（单元覆盖）**：一个有限族 {(C_j, [p_j⁻, p_j⁺], [w_j⁻, w_j⁺])}_j 称为 (s, a) 的认证覆盖，如果：
- 存在 P_a(s, ·) 的划分 {E_j}，使 P_a(s, E_j) ∈ [p_j⁻, p_j⁺]；
- E_j 中每个后继都落在状态单元 C_j 里；
- 其奖励落在 [w_j⁻, w_j⁺] 里。
单元 C_j 是坐标盒乘以离散部分（模式、命令、订单身份），后验质量也取区间。

**定理 I（区间 Bellman 包络）**：设对每个单元有函数 V⁻(C) ≤ inf_{x∈C} V(x)、V⁺(C) ≥ sup_{x∈C} V(x)。由区间期望的单调性（核非负）：

Q(s, a) ∈ [ Σ_j min_{p∈[p_j⁻,p_j⁺], Σp=1} p·(w_j⁻ + V⁻(C_j)) , Σ_j max_{p,Σp=1} p·(w_j⁺ + V⁺(C_j)) ]

其中两端是对总质量为 1 的线性规划：按 w + V 的值排序后贪心分配质量即可精确求解。V(s) = max_a Q(s, a) 的包络取各动作端点的逐分量最大。

证明：Q(s,a) = ∫ (c + V) dP_a = Σ_j ∫_{E_j} (c + V) dP_a，而在 E_j 上 c + V ∈ [w_j⁻ + V⁻(C_j), w_j⁺ + V⁺(C_j)]，P_a(E_j) ∈ [p_j⁻, p_j⁺]，Σ_j P_a(E_j) = 1。所以 Q 落在受这些约束的线性规划的最小值和最大值之间。□

**递归**：对单元本身再做一步区间 Bellman，即从单元 C 出发的覆盖要覆盖 C 内所有状态的精确后继，就得到 V^±(C) 的递归。递归在窗口末端终止于 §14 的 [J_g⁻(C), Ū⁺(C)]：Ū 对坐标是显式、单调、可区间求值的；J_g 的单元下界要对单元做同样的区间递归，或者用 −Ū_abs(C) 兜底。

**门控和资格边界**：保证金、预算、资格等 guard 为 0 的边界，作为单元划分的必要切面。跨越 guard 的单元必须切开，绝不插值。若切到最小单元宽度仍跨越 guard，该单元的 V^± 取两侧端点的并。这会使区间变宽，但仍然成立。

**尾部**：价格轴是布朗扩散，坐标盒必须是有界的，盒外的概率质量记为尾部。尾部的贡献不能用 P(tail)·sup|V| 定界，因为 sup|V| 可能无界；要用 §14 的期望界：|V(x)| ≤ Ū_abs(x)，而 Ū_abs 对价格坐标至多线性增长，所以 E[|V|·1_tail] ≤ E[Ū_abs(X)·1_tail]。对高斯尾，这可以显式求出：用一阶矩 E[|X|·1{|X|>r}] 的闭式。

**输出的误差分解**：根动作的区间宽度可分解为下列各项，逐项记录 Known/Unknown：
- 首达概率包络宽度
- 单元宽度引起的 V 跨度
- 尾部
- 末端区间（§14）
- 舍入

`joint_finite_operator_error` 只有在根节点所有动作的区间都由覆盖算出时才退出 Unknown。

**最小反例（必须拒绝）**：一个单元跨越资格阈值 b = 1/2，左侧 V = 0、右侧 V = 1。在单元中点插值得到 0.5，并声称误差 ≤ Lipschitz·宽度，这是错的。正确做法是切开，或者取 [0, 1]。

状态：定理 I 和递归的终止 ProvenUnderAssumptions。

**已实现的覆盖（2026-11-17）**：最粗的认证覆盖。由 §14，任意可容许策略从 S 出发的期望增量财富 ∈ [−Ū_abs(S), Ū(S)]：Ū_abs 就是 §14 的界，只把截距改为 |c₀|，所以 V(S) ≥ 任一固定策略的值 ≥ −Ū_abs。于是：
- 对后继确定为 S′ 的干预动作，Q ∈ [r − Ū_abs(S′), r + Ū(S′)]；
- 对等待动作，Q ∈ [−Ū_abs(S), Ū(S)]；
- 不新增风险策略的价值 ≤ Ū(S)。

rooted window 的根节点动作用这些区间作为认证的 Q 包络，`joint_finite_operator_error` 由此退出 Unknown。东京真实发布上，verify-release 的 unknown_error_terms 只剩 statistical_scope、path_risk、adl_and_exit_branches。

**未做单元细分的原因**：这个模型的价格扩散系数为 σ_mark≈77、σ_edge≈113 tick/√s，60 秒窗口内坐标盒会扩张到上千 tick；每一步又按观测标签分叉，带时间区间的单元无法合并。完整递归到窗口末端在任何算力预算内都不可行，只递归几步的话，叶子节点只能取同样的全域包络，结果不会更紧。因此按 #110 的规定保持宽区间。这个包络很宽，风险动作的认证下界不会超过安全上界，门控不会放行新增风险，这是诚实的结果，不是遗漏。

**适用域（#172 修正）**：Ū 的推导用到执行模板的最大价格偏移和每次事件的成交手数（由模板数量系数得出），所以它只界住“命令都在执行模板之内”的策略，不界住模板之外的合法价格、数量和档位。决策报告里的 `template_scope_upper = max(Ū − L_best, 0)` 只是模板域内的候选外差距上界；全合法域的 `scope_gap` 仍为 Unknown，任何地方都不得把前者当成后者。


## 16. 成对动作差：安全值精确为零与“立即处置”耦合（#110 A，2026-11-18）

目标是直接界住门控真正比较的量 Q(S, a_risk) − V_safe(S)，不再用两个独立的绝对区间相减。

**命题 Z（安全值精确为零）。** 设：
- 后验已解决：每个分支空仓、无挂单、无在途命令、无终端声明、无未结通知（`JointExitPolicy::resolved`）；
- 发布具备 §14 的结构，因此只有自身成交和减仓事件移动财富（`ContinuationBound::derive` 成立）；
- 从当前各模式出发，经任何非新增风险动作或任何事件可达的每个模式都是空仓模式，且其终端、事件、连续速率和干预的财富字段全为零（`no_new_risk_value_is_zero` 逐项检查）。

那么任何不新增风险的策略（包括 T 之后的处置 g）的增量财富恒为 0，所以 V_safe(S) = 0，没有误差。

证明：非新增风险动作不能产生订单或持仓，所以可达状态都在上述闭包里；闭包里所有财富字段为零，于是每条路径的增量财富都是 0，期望也是 0。∎

**命题 C（有条件的立即处置策略下界；合法性尚待独立证成）。** 对确定后继为 S′、即时报酬 r 的干预动作 a，**只有当**“先提交 a，随后在 t<T 立刻启动同一处置政策 g”确属当时授权、请求预算、执行时钟和风险状态下**可实施的继续策略** π_a，而且所有可能随机后继/未知命令结局和真实费用都已按 K 计入、处置数值误差 ε_g 有严格覆盖时，才由可行策略嵌入推出 `Q(S,a) ≥ r + J_g(S′) − ε_g`。如果立即 g 只在 T 后有许可、会越过 request/退出上限、存在遗漏的随机后继或下界与被检查的路径风险续行策略不同，该候选下界必须为 Unknown/None。该下界是**一条策略的价值下界**，不是两个行动在共同随机驱动下的完整 pairwise advantage 认证。代码自 2026-11-18 起**不再计算、也不用它门控**（`window.rs` 只保留对所有可容许策略成立的 §15 包络与命题 Z）；#56 尚未独立完成上述生产适用前提。

**门控含义。** 当且仅当命题 Z 的 resolved-flat 零财富闭包完全成立，且命题 C 的同一 π_a **提前处置合法、数值证书和全路径风险资格**全部成立时，才可尝试比较 `r+J_g(S′)−ε_g > 0 = V_safe`。这最多证明该具体候选策略相对所有不新增风险策略的**模型内**条件优势，不代表完整全动作域最优或真实 Own Fill 经济资格；通常非常保守。缺任何条件不应改为“只看竞态成交便可 Post”。

**仍为 Unknown 的部分：**
- **Keep vs Cancel：** Keep 是持有流，它的耦合下界需要“持有到下一次复核再处置”的值，而这要求认证首达算子（合同第 2 项）。在那之前，Keep 只能用 §15 的包络。
- **成交后的被动平仓：** 用嵌套的模仿策略（成交后挂反向单，T 时由 g 处置）给出更紧的下界，需要单订单的带杀死率 Feynman–Kac 积分（价格守卫让成交与 Z 相关）以及首达算子。
- **非空仓状态的安全上界：** 命题 Z 只适用于已解决的空仓状态，其他状态仍用图上的受限值或 Ū。

状态分级：**命题 Z** 是条件性代数/闭包论证（源码有条件检查，仍需 #56 对真实 Release 作用域独立复核）；**命题 C** 的一般数学推论是 `ProvenUnderAssumptions`，但 **t<T 立即 g 的可实施性、随机后继完整覆盖与同一继续策略风险**在当前实现尚未认证，因此 **当前生产适用状态为 Unknown**，不得以 PR #189 合并写成新增风险经济资格。


## 18. 后验等价合并与生成元点证书（#56 审查材料）

把单个后验项写成 `(m, x, τ)`。其中 `x` 包含完整 θ 条件测度、物理坐标、订单与命令、通知的事件与当前 phase、全部数量与交付记录、累计财富及路径风险资源。此处 `τ` 仅指各待通知记录的诊断性物理发生时间。合并要求 `x` 完全相同，保留 pending 顺序。现有 phase-type hazard 对给定事件、θ 与 phase 的未来计算没有 `τ` 参数；时间相关公共观测和经济时钟仍使用后验当前时间、外部历史与明确的通知字段。

对任意后续可观察事件集合 A，令 `K_A(x, dy)` 为由实际联合核给出的非归一化后继测度。两项的贡献是 `m₁ K_A(x, dy) + m₂ K_A(x, dy) = (m₁ + m₂) K_A(x, dy)`。该恒等式同时作用于无消息 survival、正消息、给定动作的财富积分及路径风险指示函数。求和后的观测似然相同；似然为正时归一化后的联合商测度也相同。沿每个可观察历史重复应用，可得到定理覆盖的全部决策步。它要求未来控制器只依赖可观察历史与商状态，且递推继续满足时间戳不变性。把历史诊断时间改为每槽最早代表值没有为风控引入新的时间规则。

证明在实数运算下成立，Rust 按现有 binary64 质量累加规则计算，仍有舍入误差。此证明不提供真实 Release 的全程浮点误差界或东京容量验收。如果未来交付率依赖真实年龄、首次越界依赖被删除的时间，或者试图合并不同物理扩散坐标、财富或风险状态，核可以不同。例：phase 0 与 phase 1 的公共交付率不等时，任何将二者作为同一 phase 的折叠都会改变下一条公共观察的到达概率。超过容量的不同状态仍产生 ComputeDeadline。

有限生成元切面使用同一 JointKernel 提取的 `(λᵢ, Sᵢ, Rᵢ)` 与连续营运流率 `r₀`。给定同一候选 H 在这些本地信息状态的有证区间，按向外舍入计算：

- `reward_rate = r₀ + Σ λᵢ Rᵢ`
- `potential_rate = ∂ₜH(S) + Σ λᵢ(H(Sᵢ) − H(S))`
- `residual_rate = reward_rate + potential_rate`

H 以增量财富计，跳跃财富单独记入补偿项一次。有隐藏交付、扩散、确定性坐标运动、运行风险资源或缺失后继 H 区间的状态不在首版证明域。点区间不提供 Dynkin 停时、域闭包、终端、冲量或尾部证书。未证明这些条件时，`L_π/U_safe` 保持 Unknown。

对一般 `LinearWealth`，连续 Mark 鞅项只有在库存取可预测的跳前值，且固定 T/g 的停止积分平方可积或经独立证明一致可积时，才可在条件期望中消去。保留 Mark 漂移、事件条件跳跃、Funding、费用与终止/失败现金流，并继续用原 Mark 路径求首次越界。用当前跳后库存乘同一次 Mark 跳跃会计入额外的 `Δq·Δm`；即使连续鞅项期望为零，带正方差的价格也可在终点平仓前越过保证金线。生产含扩散联合域的可积性与边界仍需独立验收。


### 在线稀疏边累加与收包条件化

对一步有限转移写成边 `(x, y, m_x p(y|x))`。在产生每条边时按充分目标状态 `y` 累加，与先存储所有边再求和定义同一个实数推前测度。风险状态参与目标键，增长仍受支持点预算约束。对实际已知收包坐标 `z`，仅保存满足 `projection(y)=z` 的目标，原子总质量即有限模型似然，再对该组归一化。筛选只使用已经给定且投影轴合法的收包证据。未观察扩散、首达预测与决策仍计算该模型下所有有质量的后继。两种实现的 binary64 舍入由实际求和与归一化决定。

在一维固定步长的对称有限扩散子域，12 步的 4,096 条历史只对应 13 个目标，中心权重为 924/4,096。多轴立方公式每一步只激发一个方向，方向选择本身相关。状态依赖漂移、方差、事件 hazard、财富和路径资源都可能破坏复合后的独立性。真正不同的状态不能因落在同一坐标格、条件均值相同或尾质量较小便合并。此子域不证明东京运行容量或连续首达误差。


预测首达按可观察消息与坐标先做条件分组，再对每个联合后验应用原容量上限。alpha 行和实时过滤同样忽略 pending 的诊断发生时间，向同一目标索引累加质量。回归覆盖从已有 pending 路径和本步新生成路径到达同一充分状态的情形。alpha 数值版本变更，旧 stencil 需构建和重新验证；此变更不修改 JointPosterior 的 wire schema。


### 同包消息与坐标的联合容量

令 `L_M = Σ_x m(x) k(M,x)` 为消息的未归一化密度，`L_{z|M}` 为在消息更新之后选中收到坐标的条件质量。实现保留日志分解 `log(L_M) + log(L_{z|M})`，按消息映射及真实绑定完成后的坐标筛选，再对提交的后验施加原容量。只在这一个收包事务内部验证未加支持上限的中间态，仍核对有限质量、物理和风险资源、已知事实与审计边界。真实重复包沿原短路路径返回，不再条件化。例中一个先验产生两条同消息后继，质量为 2 和 3；收到第二条的坐标后联合密度为 3、财富为 7，最后只有一个原子。该规则应用于已有同包证据；收到该包之前的潜在扩散仍需在预算内保留真实联合支持。

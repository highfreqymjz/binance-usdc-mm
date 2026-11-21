# 数学验收：已证条件性结果、历史核验与当前开放证明（审查基线 f81fff3d）

> **阅读规则：** §1–§15 包含 2026-11-16/17 带来源的数学与数值核验快照，其中的“当时已实现/最新编译”仅对其记录 SHA 有效。§16 命题 Z/C 是严格依赖前提的局部结果，命题 C 的当前生产适用性仍是 Unknown；§17 列的是**开放证明义务**。当前代码/运行状态请以 [IMPLEMENTATION_STATUS](IMPLEMENTATION_STATUS.md) 和 [路线图](CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md) 为准，不能拿历史编译日志充当最新实现的 Pass。
> 本仓库当前不包含自动化测试目标、测试夹具或测试命令入口。本文及 `docs/evidence/` 中出现的历史测试命令和通过数字仅保留为当时版本的审计记录，不能作为当前源码的可执行接口。

本轮复核的对象是线上实际执行的 π：策略/回退身份、Lπ、完整 U_safe、同策略风险到固定 T/g 必须对齐。以下点证书或条件定理不能单独关闭一轮。

### #96：连续送达后的 FSP 逃逸矩

对已逃逸且仍静默的路径，`SlotMoment` 携带 `A ≥ ∫exp(aN)` 和可选 `D ≥ ∫|W|exp(aN)`，其中 `a>0`，`N` 是公共、成交、完成通知的槽位上限，`W` 为累计财富。静默时按未归一化概率积分，收包时按该包的时间密度积分，再以同一证据归一化。两个矩同属一条路径，不假设槽位数与财富独立。

设每个物理跳至多新增 `B` 个槽位，全部模式上的槽位出生速率上界为 `R`，绝对财富活动速率上界为 `C`。由 `exp(ab)-1 ≤ ab exp(aB)`，静默生成元在 `exp(aN)` 上的增长率至多 `k=a exp(aB) R`。运行和跳跃报酬对第二个矩增加的速率至多 `exp(aB) C A`。在非爆炸前提下，停在首次逃逸处应用这两个不等式，剩余时长以整段时长保守代替。若此前遗漏状态缺少物理锚点，不用当前保留分支的 Hawkes 初值证明这些路径非爆炸。

送达强度至多 `νN`，送达不增槽。取 `0<b<a`，利用 `N exp(bN) ≤ exp(aN)/(a-b)`，收包后的两个矩分别至多 `νA/(a-b)`、`νD/(a-b)`；目的地容量外的已枚举密度另加一次。即时命令按该包全局强度及自身报酬界更新。指数或分母不可表示、全域增长界缺失时，失去的是相应的可选矩；已有一阶界仍可单独使用。这是静态离散 FSP 及已支持的独立连续块上的接续界，不覆盖一般价格耦合或同策略到 T/g 的全路径风险。

### #96：点初值均值回复价格的首次越界

同一 JointKernel 的坐标障碍和账户价格障碍使用以下局部包络。前提是本段无跳、起点价格已知，生成元的标量漂移为 `a−kX`（`k>0`），加性噪声方差 `v` 为常数，含所有共同 Brownian 因子的边际方差贡献。令 `I(t)=∫₀ᵗ exp(ks)ds`。乘以积分因子后，`exp(kt)X(t)−aI(t)` 的过程律为 `x+B(q(t))`，其中 `q(t)=v I(t)(1+exp(kt))/2`。原障碍 `h` 变为单调的 `h+(kh−a)I(s)`；其两端给出路径事件的内外常数障碍。终点带的两个边缘也按同一公式变换，再用反射原理计算与命中事件的联合质量。初始已命中时只约束终点。

`I` 使用既有向外舍入的衰减及停时时钟相除计算。非点时长按 `I,q` 的单调性取区间；指数逆不可表示或正方差不能与零分离时不输出非平凡证书。每个 θ 和物理分支分别与原有静默或整包密度界结合，隐藏跳后质量仍单列。不覆盖随机交叉漂移的一般多维过程，也不是同策略至 T/g 的风险证明。实际 ModelRelease、Canonical 回放和独立复核尚未在此条提供。

**带 Gaussian 初值的坐标首达。** 在同一物理分支及 θ 内，若起始坐标为 `N(m,v)`，可将无漂移比较过程表示为 `m+B(v+s)`；这里 `s` 是本段累计方差，`[0,v]` 只是构造初值，并非真实交易历史。常数障碍在整个 `[0,v+s]` 上的反射概率（含同一终点带）给出本段上界。只在前缀命中而本段未命中的路径必定在 `v` 时位于近侧；前缀命中且回到近侧的概率为 `Q(|h−m|/√v)`。从上段整程概率减去此量得下界，同时取终点落在远侧且在带内的概率作为另一下界。无终点带时还可用起始远侧质量。`s=0` 直接计算初始 Gaussian 与障碍及终点带的交集。对移动障碍使用此前的内外常数障碍，累计时钟均取向外区间。收包强度仍由同一路径的界加权；不把初始越界事件和整包证据当作独立事件。这只针对所给 Gaussian 分支，不证明上一段的真实后验是 Gaussian，也不放宽账户保证金的点锚要求。

### #96：混合核收包后的物理模式与 θ

`JointOperatorError::marked_destination_probability` 查询整包条件下重置后 `(catalog mode, θ)` 属于某个集合的概率。对混合传播中尚未发生隐藏跳跃的路径，累计目标行 `i→j` 的瞬时强度乘以同路径静默权重及源分支质量；使用完整匹配负载。公共送达不改变模式和 θ，私有完成使用原核的命令确认映射，即时标记取实际 reset 的模式和目的 θ。路径强度和价格不要求独立。已发生隐藏跳的未定位密度与容量外目的地的密度共用一个遗漏上界，不为每个假设重复加一个尾部。集合和补集分别除以同一整包密度后取相交的概率界；分母没有正下界时不认证后验。FSP 路径直接积分实际保留的条件分量。此边缘量不含完整的价格、财富、订单身份与通知历史，不能作为下一段的完整先验，也不构成 T/g 策略价值证书。持久状态版本为 v74。

### #96：实际收包这一跳的财富

`JointOperatorError::marked_jump_wealth()` 给出本包重置的条件期望财富增量。分子为每条匹配转移的联合收包密度乘以同一转移的带符号财富，再求和，单位为模型货币单位/秒；分母是同一整包的密度（每秒）。静态 FSP 使用该行已经核过的跳跃财富，在目的地容量截断前累计。混合核在最后一个时间面板上同时包住标记率和可预测财富，使用同路径的静默权重；不假设价格、强度和报酬独立。对收包前已逃逸或已有隐藏跳跃的路径，只能用整个物理空间上对该包匹配行有效的财富范围。只固定源 θ，不把发布网格当作不变域。分母下界非正或不能包住有正密度的财富项时不返回条件期望。纯送达的本次增量为零，先前发生的成交损益仍归物理事件。

该增量已在累计财富中入账，不可再次累加。它既非整段未通知损失界，也非尾部分位数或策略到 T/g 的风险证书。状态版本 v75；没有据此认定旧 WAL 已迁移。

**从整包到本段期望财富误差。** 给定本段所表示的先验，对每个分支及点 θ，用该包的证据密度加权历史财富的路径范围；历史条件均值不能替代此范围。若无隐藏跳，运行财富率用全段坐标范围包住；库存非零时，本项只处理确定性且全段正的盯市坐标。若可能有隐藏跳，先核非爆炸性；全模式上 `|运行财富率| + Σλ|跳跃财富| ≤ C` 给出该段绝对活动的一阶矩上界 `C·Δt`。再乘整包强度上界才得到收包密度加权的活动界，不额外乘隐藏跳概率。送达使用此乘积需要槽位不会新增且起点数量有界。这一活动矩不含连续库存盯市；不能包住全部财富时不输出累计均值界。

将整段财富密度（含一次收包重置）除以同一整包的正密度区间，与最终数值后验报告的期望财富比较，填入 `expected_wealth_error`。财富算术溢出或所需矩未知不使已有概率证据失效。该量仅针对当前表示先验的一段，不是前序近似的消除、完整后验 TV、随机盯市尾损或同策略到 T/g 的证明。

### #96：收包重置后的有限投影

`marked_receipt` 在匹配整包后，按完整目的状态键聚合。同一键的密度仍相加；容量耗尽后的新目的状态进入单独的遗漏账本。设保留目的地的密度和为 R，已枚举但未保留的目的地密度和为 D，而收包前已逃逸路径的匹配密度为 E。归一化使用 R+D+E；未展开部分只有 D+E，单位均为每秒。D 不是概率，也不应在归一化中加两次。下一段以该包的归一化常数将其转为条件质量。

对 D 中每条边，用自身的密度乘以重置后的待通知数量上限及累计财富绝对值上限。若状态只携带财富的条件均值，不能用均值的绝对值代替绝对一阶矩。任一来源缺相应矩时保留未知。与收包前逃逸的矩相加后，这些量用于下一段和本包的累计财富误差，不是至 T/g 的续值或全程风险界。

## 1. 身份、边界与结论

- 唯一规范：FINAL_SYSTEM_DESIGN.md §3–7、§14.3、§16、§19；所有权：AGENT_IMPLEMENTATION_PLAN.md §2、§5。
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
- Canonical 收包经 JointKernel 条件化，保留隐藏物理分支、待通知及 phase；相同证据只消费一次，冲突重复拒绝，未知 source gap 不允许解释为无消息。
- 混合传播中的离散静默步仍是一阶 sub-Markov 步；正性、归一化和 `Propagation::tolerance` 本身不构成连续过滤误差上界。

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

JointKernel 的收包条件化通过 JointLaw/JointPosterior/PendingNotification 关联公开事件、隐藏物理成交和私有确认，支持模型内 public-first/private-first。Session 已删除 Held/Frozen 经济等待队列，Event::EvidenceApplied 同事务持久提交真实事实与联合 posterior。实际 Ledger 只按确认身份记账，不把概率当 Fill。历史 Reconciliation 与私有到达去重分别保存；空查询不是 no-fill，晚私有消息不结清所有先前 public trade。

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

## 10. 当前不能通过普通新增风险的根因

1. joint_survive.error 和一般连续/隐态/pending 的局部算子与 terminal 误差仍为 None；§9 常系数有限子域已有独立生成元证明，不能外推为全域。稀疏 V/Ŵ/Û 如实传播 Unknown；同候选安全比较需要 action lower 与 Ŵ 的误差。有限 residual 不能制造这些输入。
2. 当前 JointContinuation 精确索引有限的 (t, posterior)；连续过滤只条件化有限 cubature 原子。任意真实接收时刻、价格及由历史产生的 b/r 不保证落在该图，没有连续 evaluator、观察密度、合法集边界或覆盖证明。
3. joint_continuous_domain、joint_statistical_scope、joint_path_risk 对应实际缺失实现。risk_actions_qualified 对存在普通新风险动作的合同返回不合格；ModelRelease::admit 不接受这些 Unknown。删除标签/改 true 仍不能解决 1–2 或 4–5。
4. ActionEvidenceSummary 只保存真实诊断证据。留出 likelihood/Brier、样本数量、预测 hash、50–50 基准和历史损失不证明统一 action-conditioned 未来净财富/风险保证。需要冻结按时间顺序的真实证据、因果动作覆盖、依赖/漂移假设、置信合同与支持外差。
5. 实际 mark 财富、本机 max-loss/margin/exposure 锁存和 fill-cost budget 不等于同 K 的 path peak/holding/exposure/首次穿越/强平状态。中途 crossing 不能由首尾安全推出。
6. 当前 tail 仅覆盖 §9 的有限子域；一般真实 g、未来账户/费率/失联 reserve 的价值下界和损失上界仍 Unknown。
7. 激活须覆盖最新 committed posterior/time/account/r/所有未决订单，并在未来合法 action/successor 下闭合。共享不可变 Artifact/serde-skipped cache 减少重复复制，不证明最新 Linux P99.9 或峰值资源达标。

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

## 12. 清理状态与不得误删的能力

当前 qvi_runtime 的 Clock/decision_time 旧滚动语义、engine 的绝对浮点时间投影/逆查兼容函数、训练中的浮点精度推断旧入口已删除。Program/Artifact 使用必填固定 time_origin_ns，数值时刻与严格可逆整数观察区分，整数 T 不从浮点反推；market 的 next_event/MarkLaw 随机采样仿真链也已从所查文件删除。Dense 保留为明确数学诊断，不能生产准入。旧 schema、ActionQualification 伪证据、Session held/frozen 经济等待路径不保留永久兼容壳。

保留真实账务、保护、UNKNOWN 请求核账、长期学习、checkpoint/WAL 恢复及因果重过滤。control/action_domain/controller 在仓库承担合法整组动作编译，不能因名字删除；WalVerify/full_replay 和 training_export 的真实 evidence WAL 读取不是策略回测。任何后续清理须先核对当前引用和实际职责。

## 13. 关闭条件

本文件不关闭 #56/#107。关闭需最终 code/model/value/risk/source 身份、连续与一般退出的可检查证明、必要 Rust/协议/账务实际结果、真实前瞻分量/完整动作支持、授权 Linux 全链路及保护恢复实测、独立资金委托与经济证据。缺失项保持 Unknown/NotVerified，不修改常量、缩小手数或放松错误门制造完成。

## 同核 alpha family 实现记录（2026-11-16 本地日期）

生产继续价值现以同一未归一化观察矩阵计算当前信念下的共同策略，删除精确种子质量查表依赖。固定 chart 内任意质量、非凸合法域和零支持面通过动态 guard 处理；T 后继续合同规定的 g。实际代码、反例与检查见 [alpha family 记录](evidence/2026-11-16-alpha-family-checks.md)。这没有给出任意连续 t/X/r 的近似误差，也没有把局部系数误差自动升级为跨 guard 的全局证书；新求值器上下界保持 Unknown。

## 14. U：rooted window 末端继续价值上界（#107 第 2 项，2026-11-17）

**2026-11-18 审计更正：生产认证为 Unknown。** 下述 U1–U4 论证依赖已有挂单与在途命令的初始价格、后续价格写入、Hawkes 记忆演化及库存转移的完整约束。现有 `derive` 没有核验这些条件，故不能把下述历史实现状态用于生产证书。已有槽价可能远离窗口起始盘口，任意 memory 写入和无财富库存增长也可能使所用事件数界失效。实际 artifact 能否触发这些反例尚未验证。生产续行界的入口拒绝认证，直至同核逐路径证明和数值包围完成。有限残差证明仍按自身支持域执行。

目标：在窗口末端 W<T，对任意可容许续行策略给出 V(W,S) 的认证上界 V(W,S) ≤ Ū(S, D−W)，D=dispose_until。下界仍为 J_g(W,S)。所有奖励都是相对 W 的增量财富，处置结束时为零仓，所以 V(W,S) = E[(W,D] 内增量财富]。

**结构前提**（必须在生成模型上逐项机器核验，任何一项不成立即保持 Unknown）：

1. 布朗系统 Z=(m, b, a)，即 MarkPrice、BestBid、BestAsk 三轴。其漂移、方差和因子只依赖 Z 本身，且是常数或仿射：mark 漂移为 0；盘口边际 e_b=m−b、e_a=a−m 是 OU 过程（κ, θ, σ_e）。
2. 除自身成交的 displacement 之外，没有任何事件重置 Z 轴；交易事件只重置 Hawkes 记忆、槽价、命令价和风险预算轴。
3. 交易强度 λ 只依赖 Hawkes 记忆和深度不平衡，与 Z 无关，并且 baseline ≤ cap。
4. 自身成交的价格就是槽价或命令价，而槽价在下单时由盘口加一个有界偏移设定，偏移 |o| ≤ O。Maker 费为 0，taker 费 ≥ 0。

**引理 U1（计数一阶矩，已实现：`hawkes::Memory::expected_events_upper`）**：E[N(τ)] ≤ (I−B)⁻¹(cap·τ + c(h))。见 §3。

**引理 U2（独立的支配计数）**：取常数 cap 和点态支配核，用同一个泊松随机测度做 thinning，得到 N ≤ N_dom 的逐路径耦合。N_dom 的驱动只有独立的泊松测度，所以与 Z 独立。

**引理 U3（Z 的路径上确界）**：OU 的随机卷积 Y_s = ∫e^{−κ(s−u)}σ dW_u = σW_s − κ∫e^{−κ(s−u)}σW_u du，因此 |Y_s| ≤ 2σ·sup_{u≤s}|W_u|。由 Doob L² 不等式，E sup_{u≤τ}|W_u| ≤ 2√τ。所以：
- E[sup_{s≤τ} e(s)⁺] ≤ max(e(W), θ)⁺ + 4σ_e√τ；
- E[sup|M_s − M_W|] ≤ 2σ_m√τ（mark 无漂移）。

**命题 U（成立条件：前提 1–4，加下列开放子引理 U4）**：每个自身成交手的增量财富 ≤ v·(sup e⁺ + O + 2·sup|ΔM|)。每个交易事件的自身成交不超过 L = levels × 最大手数；IOC 减仓手数 ≤ |q_W| + 被动成交手数，而 IOC 越价不增加收益。持仓的 mark 盯市对可预测有界库存是鞅，期望为 0。由 U2 的独立性，

Ū(S, τ) = v·L·(1+1)·E[N_dom(τ)]·(E[sup e⁺] + O + 2E sup|ΔM|) + v·|q_W|·(E[sup e⁺] + 2E sup|ΔM|)。

**开放子引理 U4**：自身成交时 mark 有 displacement 跳跃（相对幅度 δ），它会改变其后其他挂单的收益，因此要对 Σ 跳跃 ≤ δ·N·L·sup m 定界。sup m 本身含跳跃，逐路径只有 (1+δ)^{N·L} 型的界，需要 Hawkes 计数的指数矩 E[e^{δLN}]。次临界多类型分支过程的指数矩在 δ 足够小时有限，但需要不动点证明及数值包络；可行的代替路线是二阶矩 E[N²]（多类型 Galton–Watson 总后代：q=(I−Bᵀ)⁻¹(v∘v)，v=(I−Bᵀ)⁻¹1）配合 δ·sup m 的线性化余项界。U4 未闭合前，continuation upper 保持 Unknown，门控不放行新增风险。

**U4 的闭合（2026-11-17）**：占优过程里，类型 j 父事件的子代是均值 ≤ B_ej 的泊松计数（标记 g<1 是对泊松计数的 thinning）。总后代的母函数 G 满足 G=lim Fⁿ(1)，F_j(x)=z·exp(Σ_e B_ej(x_e−1))；F 单调，所以任何满足 F(y)≤y 的超解 y≥1（向上舍入核验）都给出 G≤y。根事件（baseline 移民和当前记忆的直接子代）是独立泊松计数 Λ_j，所以 E[z^N] ≤ exp(Σ_j Λ_j(y_j−1))（`Memory::count_power_upper`；找不到超解时返回 None，不填数）。

跳跃项 J ≤ Y·(z₁^K−1)，其中 z₁=1+δ，K=(1+ℓ)N+Q 是全部移动财富的事件数（减仓事件严格减小 |库存|，所以减仓次数 ≤ 初始库存 + 被动成交手数），并用 K·z₁^K ≤ z₁^{2K}/(e·ln z₁) 消去交叉项。每个事件的财富按其仿射系数定界：W = c_p·p + c_m·m + c₀ ≤ |c_p|·(sup|e| + O + 2·sup|ΔM| + J) + |c_p+c_m|·(m₀ + sup|ΔM| + J) + c₀⁺。后验的上界取 Σ 质量 × 分支上界，因为完全信息下的价值不低于部分信息下的价值。

实现：`qvi_runtime/continuation_bound.rs`。`ContinuationBound::derive` 在真实模型上逐模式、逐流、逐事件机器核验前提 1–4（价格轴只受价格驱动，盘口边际为 OU，书轴不被重置，mark 只在移动财富的事件上乘性跳跃，强度与价格无关，非市场的财富事件严格减仓，财富只落在订单/命令价轴，模板价格以最优价为基准），任何一项不成立都返回原因并保持 Unknown。rooted window 末端区间为 [J_g−ε, max(Ū, J_g+ε)]。

核验记录：东京 BTCUSDC 真实数据生成的诊断发布（artifact cf19605966f3…），verify-release 的 unknown_error_terms 中已不含 joint_window_continuation_rate。

状态：U1–U4 ProvenUnderAssumptions；前提 1–4 由代码在每个发布上机器核验。浮点 exp/powf/sqrt 只做一次 next_up 外推（libm 误差 ≤1 ulp 的前提）。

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


## 17. 当前新增证明义务：Certified Residual–Advantage QVI（2026-11-18；当前审查基线 f81fff3d）

> 这是 §14–16 的**开放证明任务列表**，不是新定理已经证明。按[交付合同](CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md)由 A 实现同 K 接口，并提交 #56 独立复核。

### P0 反例 A：截断价值叶子 ≠ 未来风险为 Clear
`qvi::SparseBuilder` 的预算耗尽分支构造 value enclosure、无继续 choice；`window::path_admissible` 当前遍历已有 successor/choice。必须证明任何风险动作所依据的路径风险证书包含**每一个**未展开 BudgetLeaf、W<T 数值窗口尾部及固定 T/g 的退出；或者在无法证明时返回 Unknown。可构造当前节点保证金正、未来连续 Mark 路径可能穿越 0、节点在首达前预算截断的反例。任何用“没后继”推出“安全”的断言为 False。

### P0 反例 B：立即处置下界的授权/状态一致性
#189 命题 C 给 `Q(S,a)≥r+J_g(S')−ε_g`。#56 需核查即刻 g 在 t<T 的权限与延迟、请求容量、失联/部分成交/未通知成交、随机后继的完整条件；证明它作为 π_a 可实施，并对相同 π_a 给出风险证书（不同的贪婪后续策略不可借用）。不成立时下界 None，不以 #189 合并视为 Proven。命题 Z 仅经完全无风险可达模式的 flat/zero-wealth 闭包证明 `V_safe=0`。

### Proof A：自融资 Mark 鞅化简
从 `LinearWealth::transition_affine` 出发，列出 `dW=q_{-}dm+Σsigned_fill(m'−p)−fees+funding+cash` 的全部记账项；在 Mark 连续部分鞅、库存可预测且平方可积、合法停时的子域证明 `E∫q_{-}σdB=0`。价格/Fill 的条件跳跃、Brownian 首次越界、terminal g 和真实 funding 均仍留在原 K。给出非鞅漂移/跳跃或风险停时违反假设的反例。

### Proof B：同源信息生成元与双向策略误差
从 `JointKernel` 的可见/不可见事件、H^(θ) 记忆、交付、无消息过滤、Mark/Book 联合因子和费用/资源生成一份**同一可观察信息状态**的 `G^a`；不引入独立真实物理核。对已知函数 H 计算带向外舍入的 `∂tH+G^aH+r^a`；对合法 π 证明适用域内 Dynkin 公式、冲量剩余、终端差、非 Zeno、可积和域外尾贡献共同给出价值上/下界。安全超解必须对**所有**真实可用 no-new-risk 动作（含未来请求恢复）成立，候选下解只针对完整可实施的 π_a；只在 `L_{π_a}>U_safe` 时输出模型内严格优势。真实统计仍有独立误差/资格，不自动由确定参数数学界替代。

### Proof B2：弱首达/强 Hawkes
指数 H^(θ) 可解析衰减；仅固定相关基线的 `integrated_rate_enabled` 可直接作为条件累计危险率。随机 QR baseline、mark/Book 相关性、隐藏事件/交付与本地观察需建立 killed semigroup 或针对 H 的有证 weak first-arrival operator，给首达概率、财富、后验、guard、数值分裂及 tail 的分别误差。`local_error=None`、守恒概率和 mesh halving 不构成完整连续时间证书。Hawkes 仅在有适用次临界支配时推有限期事件数期望；禁止引入未证固定路径 λ_max。

### Proof C：动作域与群组剪枝
Proof C 用于全合法动作域的最优性误差。对一个可实施候选，`L_{π_a}>U_safe` 的严格符号只使用同根、同 T/g、同委托的两个端点；`U_safe` 必须覆盖合法安全策略的全集。根报告可以同时给出 `safe_policy_advantage` 和 Unknown 的候选/全域差距。稀疏图为实际记录的续行动作单独传播误差。未选择动作的误差不进入这条策略；截断叶没有已记录的续行。模板域或无 refill 图的最优值不充当 `U_safe`。

整组可执行 Post/Keep/Cancel/Amend/Replace/授权 Reduce 与双侧整数 ticks/lots、层数、ACK DAG、时钟 δ 必须被合法动作组并集覆盖，且其单组上界 `U(G)≥sup_{a∈G}Q(S,a)` 来自相同 K 和正确可行域的外松弛。#182 的 `q_min·2^k` 只作优先候选；#188 的 `template_scope_upper` 不得覆盖模板外；未证上界的组必须保留并声明 `scope_gap=Unknown`。

### P0 C：请求与尾部上下界方向
若未来 `RequestBudget` 允许恢复容量，禁止以“永远不 refill”的较小安全可行集合求得的 `V_safe` 冒充原问题上界。根部必须匹配实际有来源的服务器时间范围；严格概率模型下随机首次越界风险不得因价值图截断而消失。无完整 RiskMandate 不授权概率型尾损阈值。

**证据登记规范：** 每条证明绑定 K/Release/Posterior/State/T/g/风险及请求身份、数学假设、生成元算子差/适用域、向外界算法、反例和源码 SHA；标签分开 `ProvenUnderAssumptions`、`NumericallyChecked`、`StatisticallySupported`、`Unknown`；不运行就不填写 PASS。


### 第一容量阻断的开放证明（#193）

PR #193 报告东京 m12 联合过滤在约 5 秒超过 `maximum_branches=1024`，不能通过删除未通知真实事件、失真后验或随意归并状态来保留过去的数值证书。#96 提出保持全部可观察历史似然与同 K 财富/执行一致的低维表示、严格可重算的压缩误差或保守尾质量界；#110 证明其对候选策略下界/安全超解的误差如何传播；#56 负责独立核对。直到有可复核数学证书及同源性能证据，本问题记为 Unknown，不因为 #191 能更详细打印错误而宣称完成。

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

## 19. 联合计数与连续坐标条件化（#96，待 #56 独立复核）

**历史容量反例（合并记录报告，未独立复核）。** main 曾在 57304105 把本节的泊松均值换成分支上的精确整数计数。发布的 `maximum_pending` 为 8，而实盘公开事件约 215 条/秒、送达速率 ν = 22.4/s，在途条数的均值约 9.6，已超过上限；m27 运行该写法，公共连接建立 4 秒后报 `distinct posterior branches 1025 exceed limit 1024`，三次入口过载后服务停止。因此 #217 曾恢复泊松均值，并在该投影模型上使用精确稀疏化（m25 在一阶式上因 dt·ν·m > 0.5 报正性故障）。两组历史结果表明，必须同时处理分支支持增长和观察条件化误差。在 #217 报告的 m28（源码 `95f90b07`，诊断发布 `2c63823a…`，固定 T 为 2026-11-19 07:45 UTC）中，模型过滤约 5.6 秒且未报告分支超限。入口积压触发停机，期间产生 0 个决策。m27 与 m28 均为合并记录中的运行报告，原始日志独立复核及持续运行验收为 NotVerified。

**问题（NumericallyChecked，东京 m12 的一段真实 Core WAL 本地重放）。** 原过滤器在一个 10.657 ms 的演化区间内就从 1 个分支涨到超过 1024。每个计算步的增长因子约为 8（4 个高斯驱动各 2 个 sigma 点）×（1 + 物理事件类型数）。另外，收到的真实坐标与 sigma 点逐位相等的概率为零，有限格点不是连续坐标的观测律。

**命题 G（线性高斯坐标的精确矩）。** 设一组坐标 U 在当前流里满足：漂移对 U 仿射且不依赖 U 之外的坐标；扩散因子的方差不依赖 U。那么给定分支的离散状态，U 的条件均值 m 和协方差 P 满足 m′ = Φm + ∫₀^{dt} e^{As}ds·a，P′ = ΦPΦᵀ + ∫₀^{dt} e^{As}Qe^{Aᵀs}ds，Φ = e^{A·dt}。实现用这两个积分的幂级数（收敛到舍入）。仿射 reset x ↦ Jx + b 把 P 变为 JPJᵀ。精确收到 U 的一部分坐标 x_S = v 时，m ← m + P_{·S}P_{SS}⁻¹(v − m_S)，P ← P − P_{·S}P_{SS}⁻¹P_{S·}，该观测的评分是预测对数密度 log N(v; m_S, P_SS)。方差为零的坐标仍要求逐位相等。

**不精确、已如实标注的部分（Unknown）：**
- 方差只依赖自身坐标时（失衡的 Jacobi 律 σ²(1 − x²)），用步首的 E[q(x)] = q(m) + ½q″P；对二次 q 这是该时刻的精确期望，但步内按常数处理，且有界坐标的分布被投影到前两阶矩。
- 事件强度和其他非线性场在均值处取值（一阶）。
- 标记财富在条件化时随 mark 的条件均值移动 q·ℓ·Δm，这假设财富对 mark 的全部依赖来自持仓的盯市项。
- 有 path-risk 合同时不启用（仍走原来的逐点包络）。
- 决策一侧的观测结果取高斯边缘的对称求积点（2s 个，前两阶矩精确），不是连续观测。

**命题 M（到达容量时的保矩合并）。** 同一离散情形（未结通知、订单、命令、模式、θ 射线、无 path-risk、所有非矩坐标逐位相同）的分支，可用一个分支代替：质量为总和，均值和财富为质量加权平均，协方差为 Σwᵢ(Pᵢ + (xᵢ − m)(xᵢ − m)ᵀ)。总质量、前两阶矩和期望财富不变，不丢任何分支或未结事件。情形内部混合的形状、财富与被平均坐标的相关性不保留（Unknown）。常数坐标和时钟（自身订单价格、资源预算、年龄）不参与平均。

**单阶段公共回报的联合计数（基线 `358a4c2072eb`）。** 真实 Canonical 观察与控制侧使用同一个离散物理行。每个结点同时保留物理坐标、参数、执行状态、累计净财富、路径风险状态与匿名公共回报整数计数 \(N_k\)。只有无私有成交或命令完成、各参数假设均为同一单阶段拓扑的公共回报可以按标签聚合。物理跳转仍执行原 Hawkes 重置、财富、风险和订单转移，随后在步末增加计数。带有成交、完成或多阶段延迟的事件继续使用有身份的待交付记录。

- 同一参数下，已在途的 \(N=\sum_k N_k\) 条匿名消息以速率 \(\nu\) 独立送达。覆盖静默期间权重乘 \(e^{-N\nu\Delta}\)，分支的计数与记忆保持各自的物理语义。预测在子步内以 \((N_k/N)(1-e^{-N\nu\Delta})\) 为此标签的首条匿名回报概率，其他通道使用无匿名回报权重。真实回报按似然强度 \(\nu N_k\) 重加权并减一。
- 缺流使用 \(G(1-p+pz)\)，其中 \(p=e^{-\nu\Delta}\)。对每个物理原子的已有在途消息做分标签二项转移。计算一次条件计数分布并复用到该原子的物理后继，步末新生消息不参与该步稀疏化。公开送达、私有送达和即时标记仅由同一个点行回注。对原始质量检查守恒后归一化一次。
- 后验等价键保留计数。配置物理事件的联合核禁用容量保矩投影，包括当前计数恰好为零的物理历史。容量或浮点支持失败直接拒绝该次模型结果。连续条件协方差和有限网格在既有适用域内沿用原路径。

**证据和适用域。** 上述计数公式针对给定物理原子的独立指数送达子步。物理行仍使用有限网格分裂，包含真实 QR-Hawkes 物理事件与送达先后顺序的误差为 Unknown。分支上限仍可能触发 `ComputeDeadline`。FSP 逃逸质量、任意真实连续观测似然界、累计浮点误差、固定 T/g 的实际在线策略下界、非空仓全安全策略上界、完整未来路径风险与真实 Own Fill 仍未闭合。核语义 `joint-source-theta-receipt-law-v10-joint-public-counts`，State v42、Proposal replay v15、ModelRelease v16。旧版本由原有版本入口拒绝。`cargo check --workspace --all-features --offline` 和 `git diff --check` 通过。真实 WAL 恢复与同版本运行为 NotVerified。

### #56 / #110 固定 T/g 的停止残差（基线 `ede15e5`）

在有限全观察闭包中，从每个状态的固定处置区间选取一个确定的驻留势函数值 \(H(s)\)。遍历同核闭包中的全部经营流，计算 \(R_a=r_a+G^aH\) 的区间及其全域包络 \(\mathcal R\)。处置误差使用各终点的 \(g(s)-H(s)\) 包络 \(\mathcal D\)。给定时刻的继续净财富属于 \(H(s)+(T-t)\mathcal R+\mathcal D\)，覆盖适用域内的可预测切换和重新优化。

对持有流 a 至复核或首达的停止时间 \(\tau\)，同一生成元的停时恒等式给出 \(\mathbb E[W_{t+\tau}-W_t+H(S_{t+\tau})]=H(s)+\mathbb E[\tau] R_a\)。真实续值包络在此基础上加 \((T-t-\mathbb E[\tau])\mathcal R+\mathcal D\)。现有窗口求解器把这个区间与同一等待动作的归一化网格区间比较，供默认和提前复核的 `local_error` 消费。闭包只提取一次同核生成元行，停止残差复用已核验的行，点式 GeneratorOnPotential 使用同一残差算术。

支持域要求固定坐标、完全观察、闭合有限跳转、无动态请求及路径风险资源、无经营期冲量，以及可核验的固定处置。域外的联合随机首达、全合法动作覆盖、真实资金路径风险及 Own Fill 仍为 Unknown。State v41、Proposal replay v14、ModelRelease v15 和窗口策略标识 v4。手工 `cargo check --workspace --all-features --offline` 与 `git diff --check` 通过。实际 WAL 恢复未核验。

### #96 既有公共通知的同核时钟分裂（基线 `b33ba6acd1be`）

每个传播步先在当前参数与物理分支上处理已有公共在途回报，再用同一条件分支计算离散物理行。静默用无到达概率重加权并更新在途测度与坐标，来源缺口仅无条件稀疏化。该分支作为停留、隐藏切换、物理跳跃和其他回报的共同源。控制侧在相同步内为已有公共回报保留到达概率，其他通道从相同的静默条件分支发射。点行的新生回报在步末加入，下一步起进入送达时钟。正性检查读取实际传播的条件源 hazard，删除了先在未条件化端点评估一次 hazard 的扫描。

同核分裂在现有泊松投影下定义数值行。新生 Hawkes 事件和已有时钟在真实时间内交错，分裂误差和子步内的实际到达时刻仍为 Unknown。联合后验、价值和路径风险还需要相关计数、连续物理状态和域外尾部的误差传递。核身份 `joint-source-theta-receipt-law-v9-existing-public-clock-split`、State v40、Proposal replay v13、ModelRelease v14。手工 `cargo check --workspace --all-features --offline` 和 `git diff --check` 通过，实际 WAL 恢复未核验。

### #96 公共成交回报与源批次绑定（基线 `95db9bb1a209`）

实际发布器将深度与 Mark 更新用于载荷条件化，将单个聚合成交按方向及大小映射到公共回报标签。每次原子 `EvidenceApplied` 在模型更新前检查回报声明的首尾成交 ID，必须与本帧唯一 `PublicTrade` 的原生 ID 范围逐项相等。缺范围、多个成交事实、把成交送到载荷分支或缺权威帧的公共回报均不能用于后验更新。区间在隐藏成交相关性检查中只验证成交 ID 的归属。它不能确定聚合消息内的物理事件顺序、逐事件强度或独立交付时钟。

实时和 WAL 重算共用帧校验。失配时权威事实先按原路径入账，模型通过现有 `model_fault` 阻断更新。State v39、Proposal replay v12 拒绝旧版本。ModelRelease v13 的核身份保持一致。手工 `cargo check --workspace --all-features --offline` 与 `git diff --check` 通过，实际 WAL 恢复未核验。

### #96 投影模型的送达概率数值修正（基线 `cdcff8fdb72d`）

过滤静默和控制侧预测共用同一组既有在途消息的时钟系数。令 \(x=ν\Delta t\)、\(d=-\operatorname{expm1}(-x)\)、\(y=md\)。分别用 \(\exp(-x)\) 计算保留比例、\(\exp(-y)\) 计算无回报似然、\(-\operatorname{expm1}(-y)\) 计算至少一次回报的概率。避免从一减去已舍入的数值而消去正概率。计算标签速率、静默分支质量、送达后在途均值时检查乘积下溢，无法保留正支持时拒绝模型结果。

这一组公式适用于给定泊松在途投影及独立指数送达。QR-Hawkes 新生事件的强度积分、送达与其他通道的竞争时间、真实批次观测算子以及联合概率、财富和风险的截断及舍入界仍为 Unknown。

核身份 `joint-source-theta-receipt-law-v8-stable-poisson-clock`、State v38、Proposal replay v11、ModelRelease v13。旧版本从版本入口拒绝，真实订单与资金事实文件未改动。手工 `cargo check --workspace --all-features --offline` 和 `git diff --check` 通过，WAL 恢复未验证。

### #96 后验容量故障归因（基线 `ea8c07d58821`）

首次超限时，Core 用已累积的原子和触发拒绝的原子统计阶段与模型时刻、执行与风险上下文数、物理坐标、参数比例、协方差、财富、公开在途测度的各自不同值数，另记录最大离散在途项数及覆盖原子最多的至多四个公开标签。标签统计包含出现的原子数和单原子最大泊松均值。这些重叠的边际数量只描述当时已枚举的支持。它们无法度量未枚举质量、完整联合支持或尾部损失。`projected` 表示本次拒绝前是否尝试容量投影。已有状态故障字段保留完整详情，限长运行日志可能仅保留前缀。

统计只在容量检查拒绝时执行，后验原子、排序、权重、容量、固定 T/g 与风险授权沿用同一实现。`ComputeDeadline` 继续通过现有故障路径拒绝新增风险。成功 Proposal 的序列化与指纹输入未改。故障原因文本可能随 WAL 重算更新，包含故障的实际恢复为 NotVerified。

本地 `git diff --check` 和 `cargo check --workspace --all-features --offline` 通过。真实 Shadow、尾部质量与浮点累计误差界、联合随机首达界、固定 T/g 在线策略下界与全合法安全策略上界、未来路径风险、真实 Own Fill 仍待验收。对 Binance 深度消息，官方合同给出批次更新范围、前一批次水位和各档绝对数量。源批次可用于锚定盘口事实和识别断档，同一价格档内被覆盖的更新及其间的隐藏执行仍须使用条件转移律。

### 同标签离散载荷与等待动作误差（集成基线 `3cb4036e`）

对 `Other` 回报，若同一可见标签的每个潜在变体都把该来源的全部直接观测轴重置为常量，收到向量 y 的联合权重为所有相符变体强度乘先验质量之和。观察端筛选实际载荷，再归一化一次。预测端按来源实际可见的载荷分组。同载荷的不同隐藏事件仍保有各自的条件财富。条件高斯坐标采用既有观察律，量化、延迟与隐藏 Hawkes 聚集的误差仍为 Unknown。

对封闭有限生成元中的常系数等待行，令 τ 为复核时长 h 与首次跳跃时刻的较小者。区间计算给出 Eτ 及已停止收益 R = Eτ (r + Σλᵢ wᵢ)。每次真实首达后，剩余经营财富的条件均值属于 (T−t−τ) 乘全部已核验流的净财富率区间，再加固定 g 的处置区间。对 τ 取期望即可与归一化网格行比较。网格侧逐个使用后继时刻和状态的继续价值区间，两个总收益区间差的最大绝对端点进入默认与提前复核的 `local_error`。该界允许随时刻变化的后继策略，代价是区间可能较宽。模型时钟、闭包或舍入检查失败时返回 Unknown。单分支含条件协方差或在途公共测度的状态不满足驻留行的前提。

版本身份为等待证明 v3、窗口值 v5、在线策略标识 v3、Proposal replay v3、State v30。旧 Proposal 和旧 checkpoint 在版本入口拒绝。真实 WAL 恢复及 Linux Shadow 为 NotVerified。普通做市的后验近似误差、可执行续行、全安全策略、路径风险与真实 Own Fill 均仍需要同一 Release 的验证。

### 隐藏分支与预测观测（基线 `c1076315`）

对表示的高斯混合，控制器只观察预测坐标 y。求积节点的权重来自边缘观测律。每个节点的隐藏后验按实际接收入口由全部相容分支计算，权重正比于先验质量乘在 y 的条件密度，节点发自哪一个分支在控制器的信息集之外。仿射重置按 J P Jᵀ 将不确定性传给新受影响的输出轴。数值权重失去正支持时拒绝此次计算。

在轴对齐的点、线、面混合中，取与载荷相容且包含于其余相容支持的最小平面。其余高维分量在该平面的质量为零。相交但无法选定参照平面、奇异高斯子矩阵、求积节点撞到其他参考测度时拒绝。观测核身份 `joint-stratified-receipt-mixture-v3` 绑定新的值合同。对应 checkpoint 为 State v31，Proposal replay 为 v4。混合条件化解决了同一表示内的隐藏信息泄漏。向高斯族的投影、求积价值误差、量化测量律与真实执行统计仍为 Unknown。

### 固定处置的停止时刻与路径资源（基线 `ff1f8540`）

经营阶段持续至固定 T。进入 g 后，当本机与全部后验分支的仓位、订单、命令、终态成交债权及未到账的私有交付均结清时，求解器在该节点停止。已计入边收益的财富留在原路径上，剩余增量财富为零。求解、图重算和风险遍历共用此停止条件，风险记录保留该时刻的资源与首次越界。T 前空仓仍可有后续经营现金流。窗口截断、计算容量耗尽、处置期满时仍有仓位或未收到成交回报，均不能据此获得结清路径资格。

固定处置身份 v4、窗口合同 v2、窗口求解 v6、Proposal replay v5、State v32 绑定本轮语义。学习恢复在有持久游标时读取原名归档 WAL 段，先从创世序号和零前哈希核对整条链、游标、未成熟标签及当前链头，再向学习归档发布。缺段、变换文件或校验失败拒绝恢复。生产模型的后验误差、实际续行、全安全策略上界与 Own Fill 统计资格仍待同一 Release 验收。

### 固定 g 的逐状态清算财富与正强度首达（基线 `f69c150`）

在已核验的封闭全观察域内，坐标在两次事件之间静止。核在每个可达点用向外区间核验强度、运行财富、跳跃财富和完整仿射重置的精确值，允许一次可见回报将价格或其他坐标重置到另一个可达点。回报采用实际观测投影。`JointExitTailContract` 授予同一模型处置规则延续到结清的语义，实际发单授权另行核验。

设状态 i 的处置规则指定流 a，总强度为 λᵢ，逐标记跳跃强度为 λᵢₖ。未结清时每跳平均收益为 bᵢ = rᵢ/λᵢ + Σₖ(λᵢₖ/λᵢ)wᵢₖ。结清边界增量为零。在未结清状态上取次随机转移矩阵 P。以向外区间递推部分财富 Bₙ 和生存概率 Pⁿ1。当 q = maxᵢ(Pⁿ1)ᵢ 的上界严格小于 1 时，期望跳数有限。有限域上所有未结清状态的持有率均严格为正，故累计财富可积。由 V = Bₙ + PⁿV 得统一下界 min(0,min Bₙ)/(1−q) 和上界 max(0,max Bₙ)/(1−q)。再用各状态的生存区间约束剩余财富，并交叠每轮有效区间。迭代预算结束时保留实际宽度。无收缩证明、缺少 g、失联未决类无法吸收或缺少模型尾部合同时，不能取得该处置证明。

窗口在 T 及处置预算截点使用对应状态的区间。处置等待将同一 g 的源状态区间，与生产首达网格行的已停止财富加各后继 g 区间比较，涵盖不同消息到达时间的多格网。模型尾部允许时，`dispose_until` 的未结清叶也沿同一 g 估值。财富尾界本身不能证明尾部路径风险。等待证明 v4、处置求解 v3、State v33、Proposal replay v6 标识此计算。带隐藏成交、簇集到达与连续扩散的实际 Maker 域仍缺联合误差与同版本运行证据。

### 首达预测与观测共享物理事件分类（基线 `2e8075b`）

点事件阶段直接读取完整流的漂移、扩散、财富和交付律。连续阶段已经推进至该时刻时，点阶段只施加事件及其财富。含跨轴漂移或扩散的事件在不满足公共在途测度条件时保留独立分支。缺失来源区间中不可见回报的仿射重置同时作用于条件均值与协方差。由此对齐首达预测、观测存活与缺口传播的事件分类。原来的点模型副本清空了漂移与方差，使同一事件的分类取决于调用入口。

联合观察身份为 `joint-stratified-receipt-full-law-v4`，持久化 State v34、Proposal replay v7。隐藏 Hawkes 簇的条件误差和真实 Own Fill 统计资格仍为 Unknown。

### 分支条件下的在途公共回报（基线 `23a73c8f540e`）

在发布模型中，只有不带私有成交腿、也不带命令完成回报的公共事件可以按 `(公共标签, 交付阶段)` 分组。物理事件先在同一分支施加原始重置、财富和执行状态更新，再按到达后的参数状态抽取初始交付阶段。给定当前参数 θ，同组 n 个独立交付钟的阶段迁移率为 n·qθ(p,p′)，接收率为 n·λθ(p)。因此对该模型，生成元作用在不依赖组内排列的函数上只依赖整数 n。此约简不要求物理到达过程为泊松过程；它依赖于交付钟在给定状态后不再读取个体事件身份、发生时间或私有订单资料。带私有腿的事件不使用此约简。已覆盖区间的静默排除已发回报；来源缺口将同一交付率送回计数减一的后继；接收该标签时对各可能来源和参数按同一率作 Bayes 更新。过滤、预测共用计数交付入口。

整数计数和累计财富均进入容量合并分层。容量是拒绝整次计算的工作量界，不是物理事件数上界；例如 `maximum_pending=8` 时，仍未交付且再发生第九笔的正质量分支不能以八笔代替。这里**没有**得到 Hawkes 簇尾部、连续时间步长、浮点累计、混合分布保矩投影或连续观测后验的价值/路径误差界。没有由本次修改取得的 `L_pi`、`U_safe` 或真实成交资格。

东京历史制品 `b111a05a2242f28bac908d5b4c4ac662b5f253f8cb05b83984c49369d6f1aea7` 中模型文件的 SHA-256 为 `2c63823a3a35a70dd3fa72b4adc0613bdba84922bcf77474374cf35554beeec1`（manifest 源码 `511cf882eea1`）。主机内只读摘要：180 个模式、11 个坐标、1 个参数假设、1 个交付阶段；2,560 条绑定中 2,360 条仅有公共回报，涉及 10 个标签；pending/branch/observation 限额分别为 8/1024/1024。没有路径合同、处置尾部合同或动作证据摘要。此为制品结构证据，不是当前进程加载证明、延迟测量或新版本 Shadow 结果。

观察核 `joint-stratified-receipt-counted-law-v5`、后验键 `joint-posterior-key-v3-counted-receipts`、State v35、Proposal replay v8、ModelRelease v12。旧泊松均值不能恢复为某一整数计数分布；旧 release/checkpoint/proposal 不作隐式升级，也不改写历史订单或资金事实。手工离线编译仅核对集成类型；真实 WAL 回放、东京本版 Shadow、容量和未来风险仍为 NotVerified。

### 同一参数行上的即时标记、重置与财富（基线 `573041050330`）

对尚未分解的参数后验 b，即时观察 ℓ 的第 i→j 行应使用 `b.mass × P(i|b) × Kᶫᵢⱼ(xᵢ)`；其中 xᵢ 是实际静默生成元使用的源参数点。将 `Kᶫᵢⱼ` 放在平均诊断坐标处求值一般得不到同一测度。类似地，先写入目的参数 j 再做仿射重置会把 j 的诊断坐标误当作发生前坐标。现在实际即时回报、预测首达及来源缺口中的不可见即时事件共用同一标记行：按源状态执行 guard、读取率与跳跃财富，重置后才投影到 j。延迟物理标记也在写入目的参数前执行其重置。择步的 hazard 与实际传播按相同参数点评估；没有因此把用于 mesh 正性的点值当作连续时段强度上界。

变化绑定核 `joint-source-theta-receipt-law-v6`、State v36、Proposal replay v9。Release 的计数字段格式仍为 v12，数值核身份另行绑定。两 crate 的本地 `cargo check --workspace --all-features --offline` 通过；无测试、WAL 回放或该 SHA 的东京运行。本改动统一的是**给定分支和数值时刻**的标记律，不证明网格首达时间、条件财富或连续未来路径在网格之间的误差。

### 移除无输出的空仓认证路径（基线 `508a2bab3aa3`）

根窗口原先从已安装后验与账户事实构造 `FlatOnlineBounds`。唯一生产消费者拿到的在线策略下界与安全策略上界始终为空。现删除该入口及其空仓闭包和账户指纹计算，根报告直接输出原有的 Unknown。报告的序列化字段、诊断文字及根 Proposal 的指纹输入相同。State v36、Proposal replay v9 和 ModelRelease v12 沿用。已核对生产消费者仍使用有限域 Generator Residual、固定 T/g 尾界以及等待的停时财富界。

删除只由旧测试调用的 `stationary_first_arrival` 包装及对应测试，以及 State v25 的测试 checkpoint 和单一引用。保留生产停时积分、零强度计时器证明和当前恢复的版本检查。本轮的 `cargo check --workspace --all-features --offline` 和 `git diff --check` 通过。实际 WAL 回放与东京 Shadow 为 NotVerified。实际在线续行下界、全安全策略上界和完整未来路径风险仍为 Unknown。

### #56 / #110 已知在途公共回报的停止续行区间

基线 `1bd1e68885fc`。固定坐标、单状态已知参数、单一物理原子且无执行通知、动态时钟或路径风险合同时，同核有限生成元把已知在途公共回报纳入闭合搜索。标签 \(k\) 的边强度区间包住 \(\nu N_k\)。其后继沿用生产收包的计数减一规则，净财富跳变为零，并检查同样的来源坐标及报价投影。证书累计使用区间强度。有限闭包的固定处置嵌入链、停时长度、势函数生成元和窗口等待动作误差共享该行。

生产行在有限子步内分裂公共送达与其他即时事件，连续时间证明使用全部受支持边的竞争风险。窗口残差将该连续过程直到固定 \(T/g\) 的区间与实际网格行及其后继续行区间比较。若真实或网格后继不属于闭合域，局部误差保持 Unknown。正强度物理新生事件、多参数过滤、未通知成交、连续 Hawkes 运动、路径风险及全部合法经营冲量仍需相应证明。State v43、Proposal replay v16、ModelRelease v17、在线策略 v5。`git diff --check` 与 `cargo check --workspace --all-features --offline` 通过。WAL 恢复 NotVerified。

### #96 在线分支容量与代表网格的逃逸质量

基线 `bfaef5462bfc`。真实证据入口的隐连续子步和离散物理子步使用有界稀疏累加器。它先按完整物理和执行身份合并等价原子，容量不足时保留较重代表，将未保留权重写入外舍入区间。缺流守恒检查使用保留与逃逸质量之和。过滤只对保留原子归一化，同时持久记录逃逸质量相对保留质量的上界。在给定代表网格权重和同参考测度似然上界的条件下，更新用 \((b u+e)/a_{\rm lo}\)，其中 \(b\) 是旧的上界比率，\(u\) 是域外似然上界，\(e\) 是本步新增逃逸质量上界，\(a_{\rm lo}\) 是保留观察质量下界。后验逃逸概率上界为比率除以一加该比率。

静默与缺流使用 \(u=1\) 的生成元子步质量上界。公开通知的强度上界使用所有被表示或遗漏路径上的送达条数上限与最大相位送达率。对离散载荷即时标记，使用全部相关参数行和模式的常系数强度上界。连续载荷、其他不支持的强度或私有证据缺少同参考测度的上界时，投影诊断标记为 Unknown。若收到的真实消息在所有保留原子上质量为零，过滤明确返回逃逸支持未解。单支在途容量、超出缺流计数展开容量及无法建立连续测量律的情况仍可能直接停止该次更新。

WAL 的 `LikelihoodRecord` 保存此证据。重激活拒绝清除该标记。经济决策、报价准入和评分导出拒绝将有逃逸质量的后验用作完整概率律。保护、撤险及权威对账沿用现有路径。原子权重的累计浮点误差、连续与跳转分裂误差、真实条件密度、尾部财富和路径风险均需独立的证明。State v44、Proposal replay v17、ModelRelease v18。手工工作区编译和差异检查通过。WAL 恢复和实际运行验收 NotVerified。

### #96 缺流计数与显式通知容量

基线 `d915c5576064`。输入是同一物理原子、参数假设、源覆盖状态及该步开始时的整数通知计数。`public_label = null` 允许发布纯隐藏物理跳转和只有私有交付的成交。物理重置、财富和执行迁移各执行一次。只有绑定了公开交付的事件会产生公开时钟。目前生成器为普通市场物理事件显式绑定公开标签。实际聚合尺度和潜在物理事件的对应关系仍依赖发布输入。

给定独立单阶段送达率 ν，缺流后仍在途的条数具有生成函数 `(1−s+sz)^n`，其中 `s=exp(−νΔ)`。生产过滤在完整支持超过容量时用已有区间时钟取得单条存活与送达概率下界，通过多项式卷积和二进制幂保留带有整数计数的系数窗口。所有卷积项非负，每次向下取端点并删去窗口外系数，归纳可得输出逐点小于等于精确条件质量。不同标签在给定同一物理分支和参数后才相乘。本步新生通知在稀疏化之后加入。对质量为 m 的物理后继，已输出的下界质量为 wᵢ，遗漏区间由外舍入的 `m−Σwᵢ` 给出，包含窗口内向下舍入的损失。后续稀疏累加驱逐的质量另计一次。显式成交或命令通知超出容量时，其整个后继质量直接进入同一逃逸账本。严格计算入口遇到容量不足会返回 `ComputeDeadline`。

输出由在线后验、后续似然更新及已有的风险准入读取。有限窗口可能保留很少的质量，全部保留权重消失时更新仍会失败。该推导以已生成的物理网格行权重为输入。一般连续动力学、网格行权重的误差、尾部经济损失及真实 Own Fill 的行动条件证据仍为 Unknown。身份为 State v45、Proposal replay v18、ModelRelease v19、`joint-grid-support-projection-v2-notification-support`。已执行 `cargo check --workspace --all-features --offline` 和 `git diff --check`。WAL 实际恢复及运行延迟为 NotVerified。

### #96 聚合成交端点与私有成交归属

基线 `cb7f16e`。Core 将已收到的 aggTrade 聚合编号与同帧来源水位比对，同时核对首末原生成交编号。对于显式绑定一个公开回报的物理事件，若它的在途记录已经含有该首号或末号的私有成交，收到该批次时只能消耗这个事件的公开回报。两个不同的此类物理事件均要求同一批次时，该原子与当前发布的单事件回报律矛盾。反向到达的私有回报及查询使用相同的端点归属规则。后验验证检查仍在途的端点唯一性。区间内部编号仅用于排除范围外候选，保留尚无法识别的关联。

该约束适用于同一交易品种和还保有在途记录的分支。多物理事件生成一个公开批次的一般观测律、已清除通知的完整历史关联、真实成交概率与相应密度仍为 Unknown。State v46、Proposal replay v19、ModelRelease v20，联合核身份包含 `joint-source-theta-receipt-law-v11-aggregate-endpoints`。已执行手工全工作区离线编译和差异检查。交易账务、恢复与持续运行的现场验收为 NotVerified。

### #96 公共回报及即时标记的收包容量

基线 `60631d843a3e`。生产滤波按聚合成交关联或即时标记的已知载荷筛出可行后继，将各后继的未归一化似然权重直接送入同一有界联合测度。新驱逐的权重按本次收包密度的单位计入逃逸账本。若此前已有逃逸质量，其赔率上界仍须乘以本次观察在域外的似然上界。若此前支持完整，首次驱逐后的赔率上界直接为本次遗漏权重上界除以保留权重下界。随后到来的连续坐标约束缺少共同参考测度时，赔率界取 Unknown。该结果仅覆盖已生成的离散行。私有多腿回报和完整物理过程的累计误差仍待闭合。

State v47、Proposal replay v20、ModelRelease v21，投影身份 `joint-grid-support-projection-v3-receipt-row`。全工作区离线编译及差异检查通过。真实流量与恢复验收为 NotVerified。

### #96 相同原子质量的累加误差

基线 `1126319`。有界滤波在物理状态完全相同的合并点，按绝对值顺序计算 FastTwoSum 残差。若 binary64 和向上舍入，取相邻较小的可表示质量。逃逸账本通过向外舍入记录精确和与保留质量之差。对每次插入归纳可得，在给定输入二进制权重时，合并后的代表原子质量是下界，累加遗漏量计入总账。这个误差也可能在容量充足时产生。此时已有经济准入会标记该后验的误差待核。算子在生成输入权重时的乘法、连续演化及归一化仍需要各自的界。

State v48、Proposal replay v21、ModelRelease v22，投影身份 `joint-grid-support-projection-v4-directed-merge`。已执行全工作区离线编译及差异检查，真实运行证据为 NotVerified。

### #58 带参数转移的物理跳转

基线 `07687b8`。对物理转移 i→j，风险算子和点算子均在源参数 i 的坐标上计算跳转财富与仿射重置。区间映射完成后，后继诊断坐标取目的参数 j。这对含有参数坐标耦合项的重置也成立。跳后保证金需要逐笔成交的逐仓权益变化，当前证据域中取 Unknown。State v49、Proposal replay v22、ModelRelease v23，核指纹包含 `physical-risk-reset-source-theta-v1`。全工作区离线编译及差异检查通过。

### #96 真实聚合成交与即时观察不是同一送达通道

基线 `1d9ed85`。Connector 从当期 Canonical 帧取唯一的聚合成交，Core 在 WAL 帧应用时复核来源水位及完整成交载荷。成交走物理事件的延迟公共送达率，其他有标签的批次走即时标记，无标签的条件观察不消耗公共通知。发布校验区分上述两类标签；scheduled 行不能替代生产 joint 的事件时间律。私有回报与历史核账仍由原专用通道处理。

支持域：物理行发出一笔聚合成交，绑定的自有腿总量不超过该笔量、成交价一致；方向取主动方（Post-only 腿反向，Reduce IOC 同向）。价格不明而仍可能发出该观察时不能静默删去该质量。原生区间仅由端点确定所有权，区间内部不充当唯一关联。上述是必要相容性条件，并非已拟合匿名成交逐价逐量的条件分布；一般 Depth/Mark 批次密度、Own Fill 资格和经济上下界仍未证明。

核身份 `joint-source-theta-receipt-law-v12-canonical-print`，State v50 / Proposal replay v23 / ModelRelease v24。全工作区离线编译、`git diff --check` 通过；未执行测试、WAL 恢复或 Shadow。

### #96 同一物理数量律上的联合扫单行

基线 `a9e7f5b`。设 B 为收到的整数数量分箱，I 为在给定 θ、队列、命令效果和优先级下产生同一自有成交向量的整数区间。生成器现在以通道强度乘 `MarkLaw(B∩I)` 编译物理跳转行，不再把代表数量的点概率放大成分箱概率，再乘另一套排队生存概率。有限均匀段按交集长度计量；无上限几何段以 log1p / expm1 积分，避免相减两个接近 1 的生存值。正质量下溢拒绝构建。分箱内仅展开实际改变成交向量的阈值，并在分配前检查构建容量。Core 有界撤单数量的归一化也使用同一积分函数。

这是给定冻结参数、零 offset、两侧单基 Hawkes 及 FIFO 队列假设的数值点值，不是浮点误差证书；尾段的记忆重置仍用代表数量。它不单独给出实收精确数量在延迟送达时的条件律，也不是 Own Fill 统计验证。生成身份 builder-v14，State v51 / Proposal replay v24 / ModelRelease v25。仅手工编译与差异检查，不代表部署或恢复验收。

### #96 延迟收到的精确数量：由物理区间条件化

基线 `57c1c14`。发布构建不再把相同成交向量但不同数量区间的物理行混成一个标记。令 M 为物理 Hawkes 通道的数量律、I 为该行区间。物理出生强度包含 M(I)；收到 q 手时用 1[q∈I] M({q})/M(I) 乘送达强度。相同区间/方向/通道/标签的匿名在途项共享计数；观测按计数加权。不同区间保持区分，包括静默、缺流幸存计数以及显式 pending。校验编译后每个非零物理行的通道、方向、权重、数量律与同一 K 一致。旧 seed 不得在无来源律时携带在途计数。

这是生成模型中**数量**的离散条件点值，不是价格 likelihood，也不是实际市场 Own Fill 校准。非单点区间仍有 Hawkes 记忆重置近似；预测决策树仍按标签聚合，不能把该树上的反馈价值外推给能区分精确数量的在线策略。无数量律的在途行不能得到单位似然冒充实收支持。无向外舍入生产误差声明。JointLaw v5、builder-v15、State v52、Proposal replay v25、ModelRelease v26。全工作区离线手工编译与差异检查；未运行测试或部署。

### #96/#110 等后验的可观察数量分区进入等待动作

基线 `ea2b198`。在同标签、同方向且同一物理数量律 M 下，用当前可能送达行的全部整数端点形成公共分区。对其中任一格 C，每个可行行 I 都完整包含 C，具体 q∈C 的后验行权重正比于 `prior × delivery × M({q}) / M(I)`。归一化时 M({q}) 抵消，故在数量这个观测维度，按 `M(C)/M(I)` 分组预测保留全部行间鉴别信息。不公布隐藏行身份；最后一个无上界格直接积分。匿名和显式通知走同一分区，坐标仍按原始来源标签投影。无可用数量律或超过观察预算时拒绝，不回退到粗标签。有限全观察生成元不再把重叠数量支持上的计数递减当成控制器知道的行。

此等价性限于冻结核中区间内重置相同的数量标记，**不包括**逐笔价格、端点关联、真实未约减的 Hawkes 记忆、有限步长或浮点误差；不是正强度生产误差界或在线策略价值保证。State v53、Proposal replay v26、ModelRelease v27；手工编译与差异检查，不进行部署或测试。

### #96 物理 Hawkes 数量跳增的局部误差合同

基线 `55bd410`。生成计划必须声明 `maximum_sweep_jump_error`（1/s）。在不跨队列成交阈值、接收分箱的前提下，按此容差进一步细分整数数量区间；无界余尾整体满足容差时停止。每个格的强度使用其真实模型概率质量，生成程序不再把接收侧样本均量用作物理尾部激励。Mark 数量不必逐手枚举，也不再要求接收分箱连续相差一手。若建模容量或浮点精度不足则拒绝构建。

独立于分区搜索，Core 从每个编译后非零物理行读取通道、β、记忆轴及实际 reset.shift，检查单位缩放、无跨轴耦合。由 q/(q+s) 的单调性，用向外舍入的端点区间（无穷端取 1）界定所有 q 的 `|β q/(q+s) − shift|`。这个界覆盖所编码跳增本身，不包括旧记忆加上跳增时的舍入、连续衰减、事件强度反馈或整段后验/价值误差；也不认证真实市场的激励函数。JointLaw v6、builder-v16、State v54、Proposal replay v27、ModelRelease v28。已执行离线全工作区手工编译和差异检查；未测试、回放或部署。

### #96/#58 扫单跳增与确定性段上的物理记忆区间

基线 `d489edf`。物理扫单从同一源 θ、通道和成交数量区间计算真实激励区间，叠加到跳前物理记忆区间；不将代表数量的 reset.shift 视为精确跳增。该区间随路径资源保留，数值坐标仍是点算子的引用身份。确定性段若实际漂移为 `h′=c h, c≤0` 且无有效扩散，通过向外舍入的指数区间计算终点；起点与终点的区间包络包含期间的所有值（正、负初值均成立）。其他耦合坐标在这一包络上验证 Picard 包含和局部 Lipschitz，不膨胀已解析求出的轴。财富与保证金沿用同一物理段的边界，不从记忆区间推断订单或成交事实。

适用域是有已知路径起点和物理重置来源的确定性分段；不证明实际跳时分布、无消息质量、全后验累计误差或到 T/g 的路径首次越界概率。无有效证明时保留 Unknown。State v55 / Proposal replay v28 / ModelRelease v29 拒绝旧语义；不迁移历史订单或财务事实。手工检查 `cargo check --workspace --all-features --offline` 和 `git diff --check`；未运行测试、恢复、Shadow 或部署。

### #96 连续隐状态：保持混合分布，区别条件高斯与 Jacobi

基线 `d5f0689`。取消容量到限时将不同均值/财富历史投影成一个高斯的旧实现；严格路径只合并等价状态，容量不足显式失败。有界路径继续单独记账遗漏质量，不把保留部分称为完整后验。删除自依赖方差的有限差分曲率和负方差归零：Jacobi 等乘性扩散不得由两个矩伪造观测密度。Canonical 的舍入价格、派生深度和延迟观测不能仅凭潜在连续过程是高斯而按精确端点打分。缺少匹配的测量律仍拒绝，不以 cubature 命中代替。

同一核的加性噪声、仿射漂移块从 Brownian 驱动及已有协方差出发，沿漂移的输入和输出求闭包；即使单轴瞬时方差为零，其积分状态仍可获得相关的非零方差。固定 θ 前缀不随物理漂移传播。按漂移矩阵的范数缩小时间步，再合成对应的均值位移、转移矩阵及完整过程噪声协方差，用于预测与后续仿射重置。结果为数值点估计；非线性强度、一般首达、测量误差和累积舍入没有因此取得证明。该变更不声明真实 Binance 深度的连续 likelihood 已实现。

State v56 / Proposal replay v29 / ModelRelease v30；不复用旧高斯投影或重算旧决策。离线全工作区编译与差异检查；未运行测试、重放或部署。

### #96 条件执行上下文与缺流通知计数投影

基线 `4e237f2`。进入现有联合核累加器的原子按精确执行上下文分组，每组共享待通知负载、订单身份和优先级、命令效果及路径风险资源。价格与 Hawkes 坐标、θ 分布、条件协方差、财富、匿名通知计数和诊断发生时间保存在各自的联合原子中。出栈时恢复原字段，已等价原子的权重及时间合并规则沿用原合同。传播步骤之间仍采用扁平后验，组内原子上限仍然适用。

缺流分裂步内，给定来源原子和 θ，各匿名标签的旧通知幸存数服从其条件二项式。超容量时，按有向下界系数建立边际窗口，使用单调乘积行的堆在每个标签后保留至多容量个前缀。对每个实际计数向量，保留权重不超过对应条件概率。用完整来源质量减去保留权重和，统一计算截断和向下舍入的补量。补量进入现有逃逸账本，覆盖的是该分裂步的计数投影。不同物理原子之间保留联合依赖，新出生消息沿用既定时序。边际卷积在大计数下仍有二次成本，目标机延迟待测。

投影身份 `joint-grid-support-projection-v5-count-frontier`。由于改变保留支持和数值回放结果，State v57、Proposal replay v30、ModelRelease v31。一般带隐藏转移的 killed semigroup、连续价格下的弱价值误差、固定 T/g 的策略证书、Gaussian 首次越界与完整 Binance 批次 likelihood 仍为 Unknown。

### #96 条件执行上下文按引用共享与持久后验编码

基线 `4e237f2`。`JointBranch` 现在由物理 atom 与引用计数的执行上下文构成。执行上下文包括订单/命令绑定、待通知事件及路径风险资源。未改变执行事实的传播子代共享同一上下文，发生局部更新时按写时复制隔离，避免每个价格、θ、财富或协方差 atom 复制完整执行负载。累加器直接保留 atom 与共享上下文，只有被确认为等价的诊断发生时间才按旧规则取最早值。

Checkpoint 和指纹将上下文按首次出现顺序编码为表，atom 通过索引引用；解码验证索引连续、无越界且无未引用上下文，再重建共享引用。序列化身份改变，State v59、Proposal replay v34、ModelRelease v33 拒绝旧布局。

这项修改减少复制与恢复负载，不改变状态空间：atom 仍逐个传播，容量上限和缺失质量仍按现有规则处理。计数 Top-K 仍在使用；一般连续时间 killed CME/FSP、完整路径和浮点误差、首达及同一固定 T/g 的策略优势证书仍未实现，所有普通新增风险资格继续由既有 fail-closed 检查约束。执行 `cargo check --workspace --all-features --offline` 与 `git diff --check`；按要求未运行测试、Shadow、回测或实盘。

### #96 固定物理原子的条件 CME survivor 传播

基线 `5d035a2`，远端 `main` 为 `cea587289403ff58b4c6481720e055dce9e8a071`，于 2026-11-20 读取远端 refs 确认。当前分支包含该 main。条件 CME 的版本为 `joint-stationary-conditional-cme-v3-receipt-semantics`，支持投影版本为 `joint-grid-support-projection-v6-cme-tail-ledger`，两者均参与 QVI kernel fingerprint。

输入是 Canonical 接收演化中的联合后验、已发布流、传播时长和来源覆盖状态。每个固定物理原子传播同一真实生成元下的 θ 向量，返回 survivor、有限展开的 retained 质量区间、Poisson 截断遗漏质量上界和本地重建误差。survivor 进入后验接收处理，retained 与尾项进入支持投影，局部误差经标记处理、连续端点坐标条件化和最终接收返回保留到 `LikelihoodRecord.operator_error`。

非对角隐藏转移进入 `Q`。即时可观察标记从存活质量杀死，即使标记没有改变 θ。无通知通道的物理标记只有在真实重置、订单/命令/优先级、现金和其余物理状态均保持恒等时才能回注；其中的 θ 自跳在生成元中相消。缺流中的即时标记也只有在相同恒等条件成立时才回注。带公共通知的物理事件先产生 pending 或未通知计数，随后才可能送达，因此正强度的此类事件不属于这个固定物理块，交给已有联合物理—通知传播处理。已删除把这些物理出生误当作即时接收杀死质量的计算，以及恒等隐藏自跳的额外流失项。

取严格大于所有生成元 exit 上界的 `λ`，构造 `P = I + Q/λ`。exit 由非负的非对角转移与 kill 的同一和构成，故精确 `P` 次随机。区间元素只与由该构造证明的 `[0,1]` 相交，独立端点之和不充当新的概率行。当前求和支持向外区间 `z = λh` 满足 `0 < z ≤ 1`，包含精确 hazard 为 `1/2` 而区间上端略大于 `1/2` 的网格。存活向量为 `Σₖ pₖ bPᵏ`，`pₖ` 为 Poisson(z) 权重。保留到 m 项后，尾上界使用 `‖b‖₁ p_(m+1) / (1 − z/(m+2))`，其中各项均向外舍入。kill 可能移除全部遗漏幂，故尾项下界为零。

retained 账本使用有限展开的 θ 区间，不用物化端点的中点质量替代保守下界。截断尾项在归一化前进入 escaped 账本。严格容量模式同样保留该尾项，后续容量策略仍由发布的 Strict/Bounded 选择决定。每个新 Public/Other 标记都会对已有遗漏/保留 odds 重新加权。已有投影不会被 CME 结果覆盖。odds 转为遗漏概率上界使用向外区间，较大 odds 使用倒数形式避免分母溢出。局部重建误差采用向外累加，其含义限于本次接收中支持子步的未归一化局部误差之和。

支持域为每 atom 至多 64 个 θ、固定物理坐标、无扩散、无活动命令/未通知事件/路径风险、零连续现金及零隐藏转移现金、无正强度非恒等物理重置。动态 Hawkes/执行状态、带交付的物理出生和连续价格继续使用已有联合混合传播。域内数值预算不足时报错。观察 likelihood、一般转移、连续路径风险及策略优势中缺少的误差仍为 Unknown，新增 Maker 风险仍需完整资格。

本段为后续 occupation 接线前的历史状态，关于已删除接线及仅传播 survivor 的描述已由下方“条件 CME 的标记首达 occupation 接线”记录取代。一般 CME/FSP、完整路径风险、实际反馈策略的 Lπ 和全部合法安全策略的 U_safe 仍未完成。

`JointOperatorError` 增加了带 `serde(default)` 的可选诊断字段 `conditional_cme_numerical`，缺字段读为 Unknown。State v59、Proposal replay v34、ModelRelease v33 保持当前版本，kernel fingerprint 变化会拒绝复用旧条件 CME 计算结果。只执行 `git diff --check` 和离线 `cargo check --workspace --all-features --offline`，两项通过。测试、Shadow、回测、重放、实盘和恢复运行均未执行。

### #96 命令、交付与条件参数的稀疏联合 CME/FSP

实现基线为 `690d869`，于 2026-11-20 确认远端 `main` 为 `cea587289403ff58b4c6481720e055dce9e8a071`，工作分支包含该 main。条件传播指纹更新为 `joint-stationary-conditional-fsp-v4-execution`，支持账本指纹更新为 `joint-grid-support-projection-v7-fsp-count-tail`。

输入为 Canonical 接收入口中的联合后验、flow、传播时长、来源覆盖和已发布的 Strict/Bounded 容量选择。传播将物理及执行上下文作为稀疏域，保留每个上下文与 theta 的联合质量。相同状态按现有后验的物理键、订单、命令、优先级、通知阶段、未通知计数和累计财富合并。输出重新构成条件 theta 向量，消除可合并的事件历史。pending 的诊断发生时间继续使用现有等价约定。

稀疏生成元包括非对角隐藏转移、实际物理事件、命令生效、pending 阶段转移及公共和私有交付。物理事件调用现有 `joint_physical_path`，即时标记和隐藏现金跳转分别与原点传播器共用目标计算。命令和 pending 交付也与原点传播器共用一个转移枚举。来源覆盖期间，实际接收率进入 killed sink。来源缺失期间，公共接收保留 lost 标记，私有接收保留未核账数量及 completion 状态，匿名公共接收按 count × rate(theta) 进入计数死亡链。物理出生先建立 pending 或计数，后续交付率随参数跳转共同演化。

有限域使用发布的上下文容量、pending 容量及最多 64 层可达展开。Bounded 模式将域外首次离开率送入独立吸收态，累计其到当前时刻的质量。Strict 模式遇到无法容纳的域时返回现有混合传播。观察覆盖期间，离开域后的存活质量只有上界，进入 escaped 账本的下界为零。来源缺失期间，首次离开质量保留在缺流吸收态。Poisson 截断余项另行累加，其下界始终为零。

每个有限域使用严格支配 exit 的 uniformization 速率。较大强度时，以整数段数缩放时钟速率，再复合有限半群，所请求观察区间保持原值。分段除法、Poisson 权重、幂递推和余项使用向外区间。每段遗漏的质量在以后次随机段中仍按遗漏保留，上界累加。段数使用发布的 maximum_steps 限制，耗尽返回 ComputeDeadline。保留质量使用区间和，物化为条件向量产生的本地 L1 重建误差继续进入 `LikelihoodRecord.operator_error.conditional_cme_numerical`。

连续时间出生链的未求和 Poisson 幂允许任意多个公共通知。支持账本对含公共物理出生的 CME 将计数 ceiling 标为无界，后续点传播继续保留该状态。公共观察缺少有限 likelihood 上界时将 omitted/retained odds 标为 Unknown。已有点传播的一次出生上界继续按其真实离散行处理。

支持域扩展到活动命令、pending、匿名未通知计数和改变离散物理模式的零连续坐标重置。取消了原先至多 64 个 theta 的限制。theta、模式与财富依赖始终保存在同一联合测度中。隐藏及物理跳转现金仅在字段单点区间与真实字段求值一致、TwoSum 证明累计财富的二进制加法精确时进入该有限域。固定价格上的非零库存可以传播。连续漂移、扩散、协方差、连续现金、路径风险合同和一般连续重置仍由既有混合传播承担。跳转字段的上游构造及 private mark 权重误差仍须单独证明，本地 CME 数值字段只表示该子步的权重重建误差。

实际消费者为 `condition_received` 所调用的 `evolve_hybrid_with_projection`。其 survivor 进入真实接收条件化，retained/FSP/Poisson 质量进入支持账本，误差沿最终接收返回保留。旧的固定物理 atom theta-only CME 行构造及求和已被替换，公共通知出生不会再被误计成即时接收。

本次能力限于上述联合 survivor 传播。动态 Hawkes 和连续价格的认证混合传播、带标记同核首达、连续路径风险、实际反馈策略 Lπ、全部合法安全策略 U_safe，以及可复用继续价值的线上主路径仍未完成。完整观察 likelihood 和 transition error 继续为 Unknown，普通新增风险的资格检查继续生效。

按用户要求只执行源码检查、格式检查和离线编译。运行结果随本提交记录，未取得运行证据的项目保持 NotVerified。

### #96 条件 CME 的标记首达 occupation 接线

基线 `73956d0`，工作分支包含远端 `main` `cea587289403ff58b4c6481720e055dce9e8a071`。条件传播指纹更新为 `joint-stationary-conditional-fsp-v5-occupation`。此前记录中“已删除条件 CME 首达 occupation 接线”的结论已过时。

支持域内的 stationary first-arrival 现在从同一 killed conditional CME 生成元计算 survivor 和时间积分 occupation measure，再用真实标记率与重置映射构造到达质量。覆盖来源上的接收事件进入 kill；物理事件先形成 pending 或未通知计数，后续公共、私有和 completion receipt 继续按执行状态转移处理。Poisson 截断、occupation 重建及 emission-rate 映射误差在子步内累计并受严格局部预算限制，越过预算或离开支持域即拒绝。首达 silent mass 与 marked arrival mass 另做守恒检查。

此实现仅适用于条件 CME 已支持的 stationary finite-domain 路径。网格箱内到达时刻仍以箱端点代表，故 continuation、投影及完整策略价值误差仍为 Unknown。一般 Hawkes 与连续价格的认证混合传播、完整连续路径风险、实际反馈策略 `L_pi`、全部合法安全策略 `U_safe` 及完整策略价值认证仍未完成。普通新增风险继续受现有 fail-closed 资格约束。

清理了未使用的 `latent_continuous_endpoint` 包装入口及只调用该旧入口的测试断言，并移除首达 emission mass 上的恒等缩放变量。保留仍被传播逻辑使用的 `latent_endpoint` 与 `ContinuousLeg::AtEndpoint`。

### #96 联合过滤与 QVI 共用混合首达子步

基于 `main` 的 `cea5872` 和联合首达提交 `5fb6aee`。`wait_action_raw_on_mesh` 通过 `stopped_cell` 展开真实 JointKernel 的等待动作。有限平稳域仍使用 killed CME 和 occupation。带时钟、连续 Hawkes 记忆、连续价格或路径资源的已发布状态，可在原混合传播器支持的域内生成首达行。过滤和规划共用一次连续推进及其点生成元静默行。标记分支从同一个跳前端点调用公共、私有、completion 和其他观察的真实重置。只有静默质量进入下一格。终态的期望增量财富仍由 QVI 从投影后的后继计算。

有限 CME 明确拒绝该域时才使用混合分裂。CME 数值预算超限、混合行非正、容量不足和质量不守恒继续报错。混合行的到达时标仍由网格端点代表。一般连续首达、后验归一化误差、路径风险及实际策略价值的证书仍为 Unknown。Kernel 指纹包含 `joint-hybrid-cell-v1-shared-stopped-row`。普通新增 Maker 风险继续受原资格门约束。

本次证据为静态代码检查。编译、测试、恢复及 Linux Shadow 未执行。

### #96 首达静默质量与有限 CME 归一化误差

基于 `main` 的 `cea587289403ff58b4c6481720e055dce9e8a071` 与功能分支 `1a765c1846c5ee0c2018cb98280e81cd25614ace`。QVI 等待动作把前一网格格点的静默次概率测度直接传入共享 stopped row。标记质量在原动作概率单位下切分，控制器对各个观测后继分别归一化。原先逐格归一化再回乘的计算已移除。网格两侧质量不守恒、支持容量不足与正质量下溢均会拒绝该行。

有限 CME 的过滤误差以存储后验与参考后验的 half-L1 距离记账。若两份归一化前的质量相差至多 `e`，且存储质量总和 `m` 的下界大于 `e`，归一化后 half-L1 距离至多 `e/m`。实现用区间包住存储总质量，再加入实际归一化的舍入误差。分母无可靠正下界或转入移动坐标混合算子时，累计界为 Unknown。

核指纹升级为 `joint-hybrid-cell-v2-unnormalized-stopped-row`。连续首达时刻、观测投影、路径风险、固定终点 `T/g` 的价值与 `L_pi/U_safe` 仍缺完整证书。Real 的新增 Maker 风险继续由既有资格门拒绝。已执行 `git diff --check` 与两个 crate 的离线 `cargo check`。测试、恢复和 Linux Shadow 运行证据为 NotVerified。

### #96 有限 CME 在传播期间共享联合上下文

同一物理与执行状态键只保存一个上下文和一组稀疏 theta 节点。生成器展开时才恢复单 theta 状态。节点发现、容量和 FSP 逃逸判定沿用原条件。待通知发生时间的诊断差异按节点保存，出行和后验重建时恢复。静默末端质量与首达 occupation 分别用同一上下文索引重建条件测度，删除了每个 theta 保存完整物理分支、退出时再按键分组的路径。

离线 `cargo check` 和 `git diff --check` 通过。真实源上的吞吐、Peak RSS 与分支增长仍为 NotVerified。该改变覆盖已支持的有限 CME 域，连续 Hawkes 和价格状态仍需要认证混合传播。

### #96 有限 CME 保留可精确表示的物理跳变

生成器按生产 Reset 的运算顺序核实非 theta 坐标的跳变。一旦缩放、位移和坐标耦合都能在 binary64 中精确执行，实际物理目标就进入同一个条件 CME 状态索引。支持域允许有限的精确坐标跳变。存在连续运动、需要另行证明的取整或容量域外的路径沿用既有拒绝语义和误差路径。求值依旧使用原来的物理事件、命令和通知目标函数。离线 `cargo check` 和 `git diff --check` 通过。

### #96 完整覆盖下的纯静默似然误差

无坐标载荷的完整覆盖 NoMessage 直接消费已归一化的静默后验。对封闭有限 CME 域，从代表的先验出发，用每个子步的存储质量区间和前序误差计算条件存活概率区间。累乘得到整段静默概率，再与日志中实际保存的对数似然所代表的概率区间作比较。所得绝对误差进入 Core 的 `JointOperatorError.observation_likelihood`。Poisson 数值尾进入已证明的误差项。先验有未知遗漏、FSP 域有逃逸、缺失源覆盖、进入混合传播或存在数据载荷时，现有完整观测误差保持 Unknown。

核指纹包含 `joint-hybrid-cell-v3-closed-silence-likelihood`。这项误差界仅覆盖有限域内、以存储先验为条件的纯静默似然。整体转移误差和实盘认证仍为 Unknown。离线 `cargo check` 和 `git diff --check` 通过。

### #96 首达 FSP 保留有限节点并计入逃逸质量

有限 CME 对静默与带标记首达联合传播。超出深度、节点或在途通知容量的路径进入 FSP 首次出界状态。该状态在时间窗末端的质量上界与数值误差合并，覆盖遗漏路径贡献。只在上界落入按进入质量缩放的局部预算时接收该行。输出中的标记和后继均来自实际保留路径。超预算时，现有混合诊断行的误差仍为 Unknown。离线 `cargo check` 和 `git diff --check` 通过。


### #96 持久条件 PGF、匿名接收闭包与 stationary CME/FSP

2026-11-20 历史数值核查，基线 `cea587289403ff58b4c6481720e055dce9e8a071` 加当时的未提交差异。原始日志、补丁及输入清单现保存在主仓库本地归档 `data/local-archives/joint-prr-evidence-20261120/`，不参与构建，不随 Git 分发。该记录仅为当时工作区的 NumericallyChecked，不是当前 main 的运行证据。

生产过滤器在 `be20fa6` 增加了一个受限连续端点算子：当离散时钟不依赖连续坐标、标记重置保持物理坐标、无路径风险合同，且漂移和对角噪声为常数时，每个保留状态携带自己的条件 Gaussian。只有收件间隔和均值、方差更新均能精确表示，才保留连续 FSP 证据。比如 1 秒可精确表示，1 毫秒不能；时间戳可逆不等于传播时长精确。静默与不含连续坐标负载的合格标记可以续接；区间概率在每个分量内积分并计入遗漏质量。此域不含一般 Hawkes 耦合、路径越界或量化行情的测量似然。

**条件表示与实际调用**

**带标记收件的越界时间（核 v34）**。对首条 `Other` 消息及其可验证的原子负载，生产过滤器保存两种密度（单位均为每秒）：该消息的证据密度，以及价格在重置前到过非正区域且收到该消息的联合密度。对每个物理状态和 θ，在同一无隐藏跳跃路径上约束静默权重、所选消息强度和 Brownian 越界事件；有隐藏跳跃的余项不超过首次隐藏跳跃概率上界乘以跳后该标记的全局强度上界。先混合未归一化的密度，再除以正的证据下界所在区间。早期时间结点的越界 CDF 也条件于**实际收件时刻**的同一消息，不是在结点重新收件。非二进制精确的纳秒时长使用外包区间。

该记录绑定来源、epoch、序列、收件时刻和证据摘要。私有 Fill、公开送达、缺少跳后强度上界、非点初始价格或无法确定的坐标负载不能据此得到收件后风险资格。这个边缘分布不替代可继续过滤的联合端点、保证金路径或同策略终端价值；尚无此版本的真实前缀复算记录。

后验持久保存 `JointBelief` blocks。匿名消息 cohort 保存 `(label, sweep, count, presence_bits)`，条件 PGF 为

\[
 G(z)=\prod_j(1-p_j+p_jz)^{n_j}.
\]

条件包括物理原子、执行状态和 θ。共同物理原因与未知参数通过原子混合保留。给定 θ，当前 law 中匿名公共消息使用相同的单阶段交付率 `public_rates[0]`。不同 θ 可对应不同交付率。包含私有 Fill、命令 completion 或不同可观察标记的负载继续保留其身份。`JointBelief` 中每个原子仍持有完整执行上下文，物理原子数仍受支持域和计算预算约束。

缺流使用独立 thinning，静默使用 PGF tilt 和 log evidence，接收使用 `G'(z)/G'(1)`。同一可观察组的导数重新因式分解为 Bernoulli product。原因子保留 `n_j-1` 重数，每两个相邻不同 `p_j` 间加入一个参数 q，满足

\[
 \sum_j\frac{n_jp_j}{q-p_j}=0.
\]

实现采用缩放有理和、补偿求和和二分。根使用 binary64 点参数。舍入到 1 会抹去正概率零计数事件的输入显式拒绝，超出表示或求解预算的输入也显式失败。当前没有导数根的严格区间包络。

公共消息 conditioning 与 `predicted_emissions` 都消费这一持久表示。首达采用正 Gauss–Legendre measure 求积，在共同交付率时以 `x=exp(-νt)` 积分，后验本身随求积混合保留。对 N 个 Bernoulli trials，阶数为 `ceil(N/2)`，多项式精确性成立于精确算术。浮点节点、权重和导数根没有获得严格累计误差认证。总 count 极大时仍可能返回 ComputeDeadline。已删除 `CountWindow`、`retain_count_product` 和 `into_branches()` 路径。

**同核 CME/FSP 支持域**

`conditional_cme_fsp` 使用共享 JointKernel 的隐藏跳转，matrix-free uniformization 和稀疏可达支持。支持外的首次流出进入 absorbing escape，首次消息进入独立 killed 质量。大 λT 使用 stationary semigroup 二分合成并累计 Poisson tail。`evolve_hybrid_with_projection` 的无消息入口在适用域直接消费该算子。输出携带 likelihood、posterior TV 和逃逸误差，`certified=false` 保留给消费者。

`conditional_cme_first_hit` 将支持的 Markov 边界设为吸收态，给出首次消息或 horizon 前的命中质量。条件概率、期望与价值包络要求消费者提供有限 payoff 或尾部支持界。无有限匿名计数上界时使用 `public_count_ceiling=None`，下游保留 Unknown。

当前 stationary 算子对连续漂移、扩散、Gaussian covariance、Sweep、completion、非零财富速率或跳增、非点匿名 presence 以及一般 `law.path_risk` 返回域外。其局部数值界不自动认证上游模型、累计滤波、实际反馈策略或连续路径风险。

**已执行的手工核查**

一次性 Rust 核查程序及原始 Debug、Release 输出保存在上述仓库外目录。核查通过真实 `selected_action`、`condition_received` 与持久化恢复入口。独立对照使用系数卷积、逐计数闭式概率和小型 CTMC 解析式。没有重现此前转述的 300 组 / `4.44e-16` 结果。

|因子数|输入物理原子|首达输出种类|后继峰值原子|Release 单次耗时 µs|首达最大绝对差|完整剩余计数后验最大绝对差|
|---|---|---|---|---|---|---|
|2|1|2|1|196|4.510e-17|1.110e-16|
|4|1|2|2|79|4.163e-17|5.551e-17|
|8|1|2|4|132|8.327e-17|5.551e-17|
|16|1|2|8|341|4.996e-16|8.327e-17|

四组总质量偏差均为零，接收后剩余计数质量的最大相对差依次为 `1.283e-16`、`1.637e-16`、`4.366e-16`、`8.511e-16`。这是本地一次 Release 核查的计时，包含冷暖差异。Linux 生产负载分位数、RSS 和长期稳定性仍为 NotVerified。

- 16 个不同 presence 的匿名 cohorts 连续接收 16 条公共消息，全程保持一个物理原子，最终为空计数分布。
- 共同隐藏物理原因的混合 PGF 与逐计数参考一致。θ 混合分别使用 ν=3 和 ν=7，首达、静默和公共消息后的 θ posterior 与解析参考一致。
- 计数 1、100、10^9，稀有和近确定 presence，极短区间静默，subnormal、unit 和相邻 binary64 参数均有定向核查。10^9 计数的首达求积在当前预算下明确拒绝，Release 单次拒绝耗时 14 µs。
- stationary no-message 生产入口、移民-死亡逃逸包络、stiff uniformization、条件价值界和真正 first-hit 边界已核查。first-hit 与终点命中使用不同解析参考。
- 容量为二的奖励循环、加性财富均值合并、财富区间、非线性 payoff 的适用性拒绝及序列化恢复已核查。Gaussian、多 θ 和 path risk 情况保留财富历史。
- `cargo check --locked --offline --workspace --all-features` 与 `cargo check --locked --offline --workspace --no-default-features` 的最终原始输出随证据保存。本轮源码差异通过 `git diff --check`。无默认特性的编译保留 connector `main.rs` 中 `create` 未使用警告。

**格式身份与剩余工作**

State v59、ModelRelease v33，posterior key 为 `joint-posterior-key-v7-pgf-derivative-products-cme`，projection 为 `joint-grid-support-projection-v5-conditional-pgf`。旧格式缺少新条件分布和财富区间语义，当前版本拒绝旧格式。

一般非线性 Hawkes/Gaussian 联合后验的有证测度、完整真实批次消息 likelihood、累计 posterior 误差、连续 hybrid 首达与 continuation 误差、同 π/T/g 的 Value 与完整保证金路径风险仍未闭合。不同匿名因子在同 θ 下使用不同交付率也超出当前 law。上述局部核查未授予新增 Maker 风险、Real 账户资金资格或 5 ms 延迟资格。

### 2026-11-20 审计修正

针对同日 `cea5872` 静态审计，本轮补充两项安全语义。

- 续传 FSP 使用与核、时刻和后验锚点匹配的 `FilteredFspEnclosure`，保留未归一化质量区间、归一化证据和遗漏账本。仅有上一步的 TV 或逃逸标量不等于该条件测度，不能作为续传凭据。
- 动作模板校验改名为 action provenance 校验。它只验证发布模板、执行依赖、Catalog 和 evidence summary 的身份与覆盖期，不再被命名为完整 risk qualification。新增风险动作在缺少 action-conditional Own Fill、markout、退出损失与参数不确定性区间时继续返回 `Unknown`。

本修正没有设置 `JointOperatorError::certified=true`，没有把 `unidentified` 改成已识别，也没有放宽 Post/Amend 的控制门禁。普通新增风险 Maker 动作仍需同一 \(K,\pi,T,g\) 下的反馈策略下界、全部合法安全策略上界、完整路径风险及真实行动条件统计证据。


### Canonical 收包时钟的数值边界

**发布支持域的复核入口。** B 可对已加载的 `ModelRelease` 调用 `joint_support()?`。它先复核发布结构及身份，再返回整个发布内容的序列化指纹、artifact/K/先验证据身份、观测准入范围、实际绑定的轴和观察规则、Hawkes 记忆、模式与流、物理事件/通知/持仓目录、Mark Wealth 和风险资源。对 `flows_by_mode` 的每个 `(mode, flow)` 调用 `visit_flow_fields`；回调同时取得字段位置、编译后的表达式和 `ExactConstant / Enclosed / Unknown(reason)`。流内跳跃率单位为每秒，定时批次是未归一化的分类权重，跳跃财富为每次跳跃的结算货币，连续财富率为结算货币每秒。共享扩散因子的方差必须结合该因子的全部载荷读取。

`field_box` 是发布网格的物理坐标范围；对有确定源 θ 的强度、批次权重及财富行，使用该 θ 对应的点前缀。其余字段保留完整前缀包围盒。字段界只对箱内原始表达式有效，尚未施加 guard 或完成观测条件化；它不是扩散轨迹永不出箱的声明，也不是到 T/g 的价值或风险误差。整个发布指纹基于反序列化后的发布内容，不代替对制品原始文件字节的 SHA 校验。没有实际制品时不能列出某个生产版本的启用项。

`visit_receipt_channels(mode, flow, ...)` 按完整批次签名报告当前生成元声明的通道：条件投影、物理事件产生的公共通知、即时标记或不受支持。它与初始流的发布校验共用分类，也可用于查看切换流的差异；不认定已存在正强度、待交付消息或可识别的连续测量律。报告的 `observation_map` 来自实际 JointKernel，包括时钟、直接观测、订单绑定及报价边缘坐标。`ModelRelease::validate` 同时比对程序与制品的纳秒原点和整个 JointRuntime（含来源轴、复核窗口及 seed）；只核对制品自身的哈希不足以证明二者一致。

时间差从 Canonical 整数纳秒计算一次。在固定原点允许的范围内，若可精确表示为 binary64 秒，则取点；否则用相邻浮点数包住真值。静态离散 FSP 的 Poisson 权、混合路径的静默证据和实际标记收包的路径查询都使用该时间包络。前向首达 CDF 仍在标明的浮点时刻求值，不作为非点实际时钟的证据。

在无隐藏跳、自主非扩张仿射漂移的支持域内，每段的确定性轨迹由其端点包住；随机坐标必须有全路径适用的强度界。允许两个面板时分别积分隐藏和收包速率的上下界。收包密度使用末段的瞬时强度界，不使用时间平均强度。隐藏跳后的路径仍计入未解析质量；不能从无跳轨迹推断跳后状态。

对不含初始协方差或扩散噪声传播的自主坐标，`x'=a+b x` 的导数沿无跳轨迹保持符号。因此，起点未越界时，“已越界且终点属于 B”等价于终点落在 B 与障碍闭半线的交集；起点已越界时只需检查 B。非点时钟用其两端解析解的向外区间包住整个终点集合。此判据在同一分支上与静默概率、或实际收包瞬时强度相乘。不能用于价格扩散轴或跳后未知历史。

**账户越界条件化。** `account_limit_before_receipt` 是收包前的预测；`account_limit_given_silence` 是整段静默条件下的越界概率；`account_limit_at_receipt` 给出本次包重置前的联合越界密度与包密度（每秒），以及给定同一个包时的越界 CDF。数量、持仓时间、敞口时间、财富底线与逐仓保证金合并为同一分支上的事件。对提前时刻 s 的查询，只截断越界事件，不截断直到实际收包的强度权重。无跳路径的上下界乘路径一致的生存或密度包络；有隐藏跳时，其未解析贡献按同一参考测度计入上界。确定性财富在较早端点发生违反可证明命中；证明未违反则需覆盖较晚端点的整段轨迹。没有可续传的先验、无权威资源锚点、或没有正的证据下界时，不保留该条件风险证明。这些概率不含收包时的重置损失，也不覆盖收包后策略到 T/g 的风险。

静默证据与越界后验是无量纲概率；标记收包证据是对时间的密度（每秒），可以大于一。条件化要求相应证据的下界严格为正。该界针对输入代表的先验，不能替代真实 wire 测量律、累积后验误差，或到固定 T/g 的同策略财富与账户路径风险证明。此处没有真实 ModelRelease 回放或 Linux Shadow 验收结果。

**标记 FSP 的后验比较。** 仅在整包条件化和 Canonical 投影后仍持有同一 `FilteredFspEnclosure` 时比较实际输出。令 `L_i` 为第 i 个已保留成分的未归一化密度下界，`E_hi` 为整包密度上界，`n_i` 为实际后验按完整状态键汇总并归一化的权重下界。相同成分至少能耦合 `min(L_i/E_hi, n_i)` 的质量；因此这些下界之和的补数是总变差上界。协方差、PGF、执行身份、风险状态和跳跃财富必须匹配；仅保留均值的财富、未匹配状态和逃逸不获重合额度。键只忽略质量和不参与此核的诊断性发生时间。`marked_density_error_per_second` 单独比较 `exp(log_likelihood)` 与整包密度包络，而不是只比较生存条件下的瞬时强度。

`FilteredFspEnclosure::conditional_value_bound` 可在静默或实际标记后对同一策略的外部续值界积分。保留成分计入累计财富的一阶矩及未来增量；遗漏部分的未归一化累计财富绝对矩只加一次，另用遗漏质量乘以覆盖遗漏路径的未来增量范围。最后除以同一条腿的正证据。正权成分或遗漏续值缺界时返回 `None`。这不构造反馈策略，不把高斯均值当作点路径，也不提供未来策略的越界概率。

**混合核的标记密度。** `JointOperatorError::marked_density()` 返回按接收时钟秒与标记计数测度计的本包密度区间。在支持的混合路径上，若无 FSP 或边界结果可复用，则单独积分同一无跳生存与末端标记强度，并对隐藏跳后剩余密度取上界。它不要求存在 Mark Wealth 或账户风险合同；也不是对未声明的 wire 价格测量给出 Lebesgue 密度。只有密度界时，不能由此续传完整后验。

已收私有成交或完成记录的纯重传不增加评分样本。当唯一变化是来源水位，并且原核、时刻及完整先验指纹均匹配，已有 FSP 证明才能绑定更新后的先验。首次补发手续费没有经发布证明的条件测量律；已有记录的后验续传资格失效，只有种子而无记录时拒绝该模型更新。相同包内重复的成交身份拒绝，不按两次到达处理。

### 2026-11-20 固定终点 continuation 的预算传播

`solve_sparse_domain` 在共享后继超过当前路径剩余深度时，向当前完整状态请求 `budget_leaf`。该区间须覆盖相同联合核、许可策略类及固定绝对 T/g 下的全部后续价值。将整个状态替换为该区间后，已计算的父边仍按原概率和同路径奖励传播上下界。截断状态丢弃全部局部动作比较，所有动作通过同一 continuation 获得覆盖。

求解完成后从全部输入种子遍历实际引用的后继，移除截断所遗留的不可达节点并重编号。若保留图超过节点预算，求解器重新获取各输入状态的终端值或有证 continuation，并保留输入状态身份及去重规则。唯一输入状态本身超过预算、或任一必需 continuation 缺证时返回 `ComputeDeadline`。零概率边沿用原有处理。

`validate_sparse` 对非终端叶子重新调用同一模型的 `budget_leaf`，要求有限且已知的误差，并逐位核对区间表示、空动作及零图内复核次数。它继续逐边重建其余节点的概率、奖励和 Bellman 传播。复核次数表示已展开图的计算量；未来反馈策略的调用次数和执行规则需要各自的策略证明。

此实现消费现有 continuation 的适用域。实际生产挂单、在途命令、未知撤单结果、保护回退及同策略全程风险仍需对应 K 的续值和可执行策略证据；新增风险资格继续逐项检查。

### 2026-11-20 空仓闭包上的反馈价值与跳跃奖励

适用域是已核账、没有处置目标的空仓闭包。对实际 Core 比较，把所有可能重新绑定的空仓目录模式都作为起点，再沿各流的观察重置闭包。对于可预测的第 i 个隐藏状态及当前流，用向外围住现金速率和各非对角隐藏跳跃、普通标记跳跃的 `强度 × 同次财富` 之和。带 guard 的标记项同时容纳零；延迟通知不重复计奖。对非零奖励要求强度和奖励都有全坐标一致的有限界；当前支持常量及全局有界的 affine-logistic 组合。定时分类观察只允许零跳跃财富。取遍模式、隐藏态和流，包含停止计息，再积分到同一绝对 T；空仓 g 无待处置财富。使用的是可积财富跳跃的补偿公式，**不是一条样本路径上的财富范围**。

一般窗口仅在所选计划确为空命令等待、根投影一致、所有上述模式均无干预且共享可持有的流时，才把该共同下端写入可执行等待下界。观察、超时或重新决策无需复演诊断图的后继。缺少当前私有核账、同一核后验资格、条件单快照或出现非空仓分支，不能从这里推出实盘反馈资格。此界不提供有仓 Maker 策略价值、全程风险或严格新增风险优势。

### 2026-11-20 固定处置 g 的终端价值

有限同核退出链在生成器、正等待强度、即时干预和处置目标都已验证后，按反向依赖计算固定 g 的继续价值。若一个状态除原地重试外的所有去向均已求值，则由 `Vᵢ = (rᵢ + Σⱼ≠ᵢ pᵢⱼ Vⱼ) / Σⱼ≠ᵢ pᵢⱼ` 得到向外区间。这里 r 包括所有尝试的等待和跳跃财富；分母必须有严格正的下界。没有自环的行直接回代，无需相减或除法。多标记共享目的地时保留每条边。没有出路的重试环不按零值结算。

更一般的多状态循环保留有界迭代。已证明的退出后缀按其完整价值折入进入边；到达后缀的概率下界既可直接正向累加，也可由剩余生存质量上界反推，选较强者。没有严格收缩证明则保持 Unknown。此修改不改变用户批准的 g，不假定真实撤单已确认，也不把处置期望财富当成全程风险证据。

### 2026-11-20 从反馈动作到持久化发送尝试的身份

新增风险的候选身份覆盖本次联合求解摘要、选定动作、整份命令 DAG、决策时刻和复核时刻。实际 Post/Amend 在 Attempt 和交接前必须仍属于同一份持久化决策，具体命令须逐字段匹配，最新评估和因果水位也必须仍匹配。未尝试命令在所选复核时刻与 T 的较早者到期；已尝试或状态未知的命令仍走核账。同步和异步交接分别对其已声明的发送时间窗口检查该截止。Cancel/Reduce 不继承新增风险的复核期限。Proposal replay v41、State v62，旧证书不能沿用为新动作资格。

这给出了在什么条件下**仍允许尝试**某个具体动作；并没有提供“从准备到尝试”的概率分布、实际成交统计或同策略到 T/g 的风险界。不能把一项尚未交接的命令按已到达交易所计价。

### 2026-11-20 安全动作分类与有限退出链的吸收下界

空仓安全上界现在复用实际模板的 `adds_risk_offline` 判定。只有含 Post/Amend 的模板能据此从无新增风险策略中排除。纯 Cancel/Reduce、空模板或分类缺失时，不得因“含有命令”而跳过该动作并输出上界；当前空仓闭包无法为它提供证明时返回 Unknown。

对固定 g 的有限退出链，从已经求值的退出后缀沿反向边分层。只累加通向前一层的、概率下界为正的互斥首跳；保留原始边，包括共享同一目的地的不同标记。若每个剩余状态都可以证明在 D 步内以至少 p>0 的概率抵达后缀，则抵达所需期望步数不超过 D/p。用步奖励条件期望的统一有符号区间（包含零）得到剩余价值界；已折入奖励的后缀不再重复计价。这个证明不要求迭代预算至少为 D。无法形成全域正下界、数值下溢或无法表示价值界时，不使用该证明，保留原有收缩检验。此处没有估计真实撤单成功率，也不证明持仓或保证金路径安全。

### 2026-11-20 稀疏预算在分配前生效

不同状态（含终点叶子）在申请槽位前检查 maximum_states。容量不足时从当前 DFS 帧向祖先寻找同 K、固定 T/g 的完整 continuation，只用具有已知误差的界替换整帧，并立即回收仅在该帧内创建的后继和索引。早先 seed 与仍在使用的共享节点保留原索引。未找到证明时保持 ComputeDeadline；非预算错误直接上报。移除了先超限存储、再全图扫描重编号的路径。窗口先计数支持的流、复核与干预，再构造各行；超限时不以部分动作菜单计算最优值。此处限制分配，未证明任何价量动作组在价值上受支配。

### 2026-11-20 空仓续值的全程存在性

空仓财富补偿界消费 `JointKernel::nonexplosive_flow_closure`，同时检查可达模式的全部流。声明的证明范围要求连续漂移为仿射、扩散方差为非负常数，允许相关常数 Brownian 因子与非记忆坐标的 Gaussian 初始分布。全部非对角隐藏跳与观测跳强度必须具有 `slot_growth` 已实现的非负线性 Hawkes 增长包络，包含该包络支持的 Queue、Logistic 和乘积表达式。所有相关记忆轴初始为非负点值，具有无噪声非扩张自身衰减，全部观测重置的记忆尺度在 [0,1]、平移非负且无跨轴耦合。其余坐标允许仿射重置。该范围当前要求没有 scheduled law。

有限模式和流给出共同有限系数，使记忆最大值满足 M(t) ≤ M(0)+J N(t)，全部跳强度受 a+b M(t) 控制。局部化后对计数应用 Gronwall，在任意有限时域给出有限期望计数，该结论覆盖可预测的观察依赖流切换。有限次重置之间的仿射漂移与常数扩散具有全局解，因此零财富事件也受到存在性检查。已有空仓补偿率界才可积分至固定绝对 T，继承同一终端 g。此检查不使用有限发布 box 作为不变路径域。超线性记忆强度、非线性漂移或未证明的时钟切换保留未知续值，生产发布的实际支持范围仍需逐项证明。

带位置后缀的计算预算耗尽统一通过 `qvi::compute_deadline` 分类，可使用独立全策略结构续值证明恢复。该恢复仍要求完整的原策略类覆盖。在线策略身份更新到 v26，Proposal replay v48，State v71。


### 2026-11-20 连续财富的二阶矩续值

在已有空仓、无物理退出目标的可达流闭包上，常数财富补偿率不可用时，现在调用 `JointKernel::quadratic_flow_wealth_bound`。该调用复用全程非爆发检查，并要求所有物理坐标的观测重置均为绝对尺度不超过 1 的对角仿射重置。平移使用 l1 范数支配 Euclidean 范数，物理 sweep 的逐基记忆增量误差也纳入平移上界。闭包检查包含初始已知模式、每个物理分支以及每个观测重置的目标模式。

令 x 为除诊断 θ simplex 外的全部物理连续坐标，V(x)=1+|x|²。仿射漂移的截距、跨轴系数和正自身斜率给出增长项，负自身斜率可舍去作为上界。常数 Brownian 方差及共同因子的边际方差之和单独计为非负源项 a。观测强度受 L(1+|x|) 支配，若重置平移范数上界为 J，则 ΔV ≤ (2J+J²)(1+|x|)，因此该观测对 LV 的贡献不超过 2L(2J+J²)V。对全部模式、流及 θ 取最大值得 LV ≤ a+cV。隐藏 θ 跳不重置物理 x。初始 Gaussian 分支使用均值平方与各轴边际方差之和，取所有分支二阶矩的最大值 m₀。因此同一核的任意可预测流切换满足 E[V(t)] ≤ (m₀+at)exp(ct)。

财富场允许仿射坐标项加全局有界的已有非线性表达式。它们的系数绝对值之和给出 |f| ≤ W(1+|x|) 及 |f| ≤ WV。普通跳财富的绝对补偿率由 2LWV 控制，running 财富由 WV 控制，均使用向外舍入区间。总系数 d 给出固定剩余时长 h 下的增量财富界 [-B,B]，其中 B=d(m₀+ah)h exp(ch)。计算使用既有认证指数区间，指数超出实现支持范围时返回未知。没有把 Gaussian 均值当作点路径，也没有使用发布 box 截去路径。停止累积和未来合法流切换均被该界覆盖，终端仍使用同一绝对 T 与空仓 g。

这扩展了具有无界连续财富依赖的空仓 BudgetLeaf 和线上等待价值界。包含实际持仓、未确认撤单和在途订单的完整安全策略类，以及实际新增风险反馈策略的全程风险仍待交付。在线策略身份更新到 v27，Proposal replay v49，State v72。


### 2026-11-20 预算耗尽后的持久化反馈与撤单

实际入口 `Engine::assess_continuous`、`decide_continuous` 和 `record_continuous_assessment` 在计算预算耗尽时提交 `ContinuousComputeDeadline`。Core 校验同一已交付信息和模型时钟，撤销上一轮发送资格及 Review 定时，并在 State 中保留保护撤单义务。该事件使用 WAL Safety 预算。条件后验与实际持仓、在途命令继续由原观察及订单生命周期更新。

拒绝的 `ContinuousAssessment` 同样持久化撤单义务，记录使用 Safety 预算。配置的恢复撤单寿命通过 `ProtectiveCancelRequested` 持久化。Core 默认寿命取已有安全合同的 `health_ttl_ms`。新入场策略的证书仍需覆盖实际使用的寿命和后续政策。获得完整资格并提交新的 `ContinuousDecision` 才可用新策略替代这项义务。

`next_work` 优先撤回尚未发送的 Post、Amend 及 Replace 子命令，保留已发送父命令的核账义务。等待中的命令解除后，调度器直接生成 `ProtectiveCancel`，并由同步 Session 与异步 Driver 提交原 `Prepare`。订单收到终态证据之前仍有敞口。过期撤单可以经原 ExpireUnsent 路径释放，再由保留的义务生成下一次合法撤单。Restart 保留该义务，原恢复路径继续将已尝试命令置为 UNKNOWN，并核账后继续保护。

Connector 中原 `cancel_resting` 构造与重复调度判断已删除，调用统一进入 Core。外层计算预算耗尽保持可继续接收条件观察。此阶段提供实际可执行回退链，完整 Post/Keep/Cancel/Amend/Replace/Review 的同策略价值和风险证明仍待交付。策略身份 v28，Proposal replay v50，State v73。已执行离线全特性 workspace 编译及 diff 空白检查，未运行测试。

### 2026-11-20 非作者静态经济证明复核

由独立子 Agent Einstein 只读复核本节之前的非爆发与二阶矩续值推导，复核基线 HEAD 为 `f89fd9544faada66a725fcde102c97a4684421b6`。复核使用同一工作区，覆盖以下源码内容。

- `crates/mm-core/src/joint/belief_qvi/slot_growth.rs`，SHA-256 `ee55a40d16c28be1649bba8277a09ced02785465b51d3c40fe98160edd5bd102`。
- `crates/mm-core/src/joint/qvi_runtime/continuation_bound.rs`，SHA-256 `222735d0727b706bac4f124ad50e65dec97ec019fa6e9a41c5e7c2c1ed35fe2a`。

复核结论为受限空仓、仅流切换域内的 ProvenUnderAssumptions。审查者逐项复核了记忆驱动的有限期望跳数、初始与观测目标模式闭包、Gaussian 初始二阶矩、共同扩散方差、收缩仿射重置的增长系数，以及强度乘跳跃财富的绝对补偿界。上述前提支持 `E[V(X_s)] ≤ (m₀+as)exp(cs)` 和固定剩余时长的 `|E[ΔW_h]| ≤ d(m₀+ah)h exp(ch)`，当前消费端保持相同绝对 T 与已解决空仓的终端增量约定。

复核依赖上游有限模型校验、归一化后验、合法协方差、诊断 simplex 坐标及物理 sweep 增量误差合同。上游证明、非零算子误差传播、实际持仓、挂单、在途命令及新增风险反馈策略的全程风险仍有待复核。该复核未运行测试或真实执行。#56 保持未完成。


### 2026-11-20 实际执行事实绑定反馈决策

Core 在提交 ContinuousDecision、准备实际命令并应用同核干预之后，持久化实际执行事实指纹。指纹覆盖仓位、各订单的代际、价格、总量、累计成交、终态、pending 和 reduce-only、未解决命令与终态报告，并包括干预后的模型模式。Review 调度与 Maker 发送资格共同消费该指纹。同一模式编号内的执行事实变化会触发重新决策，并撤销未发送 Maker 命令的旧资格。决策清除、故障及 Restart 同时清除这项身份。

同一计划的本地 Prepared 到 Attempted 转换保留指纹，以允许正常逐条发送和发送后的资格复查。Waiting、UNKNOWN、完成及依赖释放仍分别改变指纹。此规则只定义实际反馈行为，完整反馈策略的价值和风险证明仍有缺口，保护撤单寿命的配置尚需纳入候选策略身份。在线策略身份 v29，Proposal replay v51，State v76。

已执行 `cargo check --workspace --all-features --locked --offline`，编译成功。未运行测试。


### 2026-11-20 反馈保护配置与本地发送前缀

Core 的 `feedback_cancel_ttl_ns` 在 State 中持久化，初始值由已有安全合同的健康寿命导出。连接器在观察及决策入口通过 `FeedbackProtectionConfigured` 提交实际 ModelRelease 恢复配置，后续候选 Proposal 和候选哈希包含这项寿命。拒绝评估、ComputeDeadline 和显式保护请求使用已提交值。修改配置会撤销旧决策与评估，已有反馈或保护义务转入新配置的保护调度。配置与保护请求均使用 WAL Safety 类。Restart 保留配置与保护义务。

补充上一节的发送语义。执行事实指纹使用精确的命令状态，成功提交并完成本地模型迁移的 Maker Attempt 在同一事件内推进执行指纹与发送水位。Attempt 先通过原决策的发送资格、账户风险、请求预算与独立保护校验，再持久化新的前缀，供 socket 前复查消费。新行情或私有观察不能通过这个本地前缀推进旧资格。ACK、Fill、Timeout、过期和依赖释放继续使旧资格失效。连续核迁移失败保持 ModelUnavailable，重启清除旧发送身份并保留 UNKNOWN 核账。

此变更交付实际反馈身份与消费路径。实际持仓、挂单、在途及 UNKNOWN 状态下从当前时刻到同一 T/g 的策略价值界、非零核误差消费、同策略全程风险和完整动作组剪枝仍待实现。策略身份 v30，Proposal replay v52，State v77。已执行离线全特性 workspace 编译，未运行测试。

非作者源码复核发现两项仍待完成的本地执行续接。真实发送入口使用新的单调时间，当前本地迁移要求该时间与已过滤 posterior 一致，缺少期间因果演化时会进入 ModelUnavailable。即使时间一致，本地迁移尚未同步推前 filtered_fsp 的 retained 测度及 continuation_anchor，下一次观察会判定前缀不连续。这两项均影响正常发送和后续控制资格，本次编译结果仅证明构建成功。


### 2026-11-20 本地生命周期的保留测度推前

Core 本地迁移现在同时计算 posterior、已知投影和 likelihood record，三者全部验证后在同一事件内提交。FSP 的每个正上界 cell 使用相同 common facts 恢复单分支状态，调用原有 `apply_local_execution` 与真实执行身份绑定，并保留原区间权重。财富值、财富界、均值语义、完整 pending 通知内容、unnotified 计数分布与路径风险历史均校验保持。输入端点时间、kernel version 和旧 continuation_anchor 必须一致，成功后才更新端点指纹。

非作者复核指出，仅扫描全 catalog 的 local binding 无法证明 omitted paths 上目标 canonical command identity 存在且处于相同 phase，因此已删除这一不充分判据。目前只有 omitted_weight.upper 为零的完整保留测度能够通过本地续接；正省略质量会明确报告 identity/phase 支持未证明并进入既有模型不可用保护。最终生产目标仍包含非零截断误差与真实多槽目录，该支持不变量及发送前因果时间传播仍待实现。整体反馈合同、价值界和风险资格仍未完成。

此次改变 durable replay 语义，State v78、Proposal replay v53、在线策略身份 v31。已执行 `cargo check --workspace --all-features --locked --offline` 和 `git diff --check`，均成功。按用户要求未运行测试。

非作者 Galileo 对本地推前差异完成只读复核，未发现当前零 omitted 分支新增的可确认错误证书或推前运行错误。复核同时确认正 omitted 支持证明与实际发送时刻的因果演化仍未完成。复核未执行测试或真实发送。


### 2026-11-20 决策干预与 FSP 端点的原子迁移

`ContinuousDecision`、模型处置 `SafeExit` 和历史动作重过滤共用动作迁移入口。名义 posterior 与 FSP 的每个正上界 retained cell 使用相同的 `apply_prepared_choice`、真实 Core 命令绑定和请求资源更新。正常决策与历史重过滤在此次迁移内安装整个 posterior 的规范 common projection，随后绑定最终 continuation_anchor。所有单分支结果必须保持原端点时刻、单分支结构、完整 pending 通知和 unnotified 分布，且 common mode、坐标、命令与订单身份必须与名义结果一致。区间质量沿确定性动作保持。

本地生命周期仍逐项验证财富、财富界、均值语义和 path history 保持。真实干预允许原联合核的冲量财富与路径状态更新，映射后重新计算累计财富期望误差。历史观察的 likelihood 与计数保留，动作自身不新增观察证据。posterior 与 likelihood 共同验证成功后才写入 Core 状态。

正 omitted 质量的动作身份与 phase 支持仍缺少完整证明，继续拒绝认证该推前。Core 已验证并准备的授权处置命令在模型推前失败时触发既有 ModelUnavailable，合法保护操作继续执行。真实发送前的因果时间传播、非零截断下的完整动作支持、同 T/g 的策略价值界和全期限风险仍待实现。

此次修改使用 State v79、Proposal replay v54、在线策略身份 v32。已执行离线全特性 workspace 编译与差异检查，未运行测试。非作者 Maxwell 完成三个调用入口、保留测度推前、财富误差、最终 common projection/anchor、WAL 原子边界及处置失败保护的只读复核，未发现本次差异中可确认的新增缺陷。结论以前置动作算子正确支持整个 cell 为前提，本次未扩展证明该算子的所有数学支持域，也未执行真实发送。


### 2026-11-20 截断路径上的命令身份支持

FSP 端点新增 CommandSupport，记录完整前驱支持中各命令身份的可能目录位置及可能缺席标志。精确初值从全部正质量分支建立，零 omitted 前驱从全部正上界 retained cells 建立。正 omitted 前驱必须沿用完整支持证明。隐藏物理事件按目录映射做任意有限跳闭包，覆盖 Poisson 截断尾部。公共收包保持身份位置，私有完成收包包含实际确认映射与可能的无操作，Other 收包覆盖相同观察标签的全部目录变体。

独立本地生命周期入口记录真实名义执行序列，并逐步验证活动身份在全部可能路径上存在、每个可能位置都有目标状态映射。认证推前同时迁移 retained 测度与 omitted 命令支持。缺少完整前驱支持或任一位置映射时继续拒绝认证。支持证明的归纳来源由同核内部生成及持久化链承担，结构校验和 retained 覆盖校验不能单独重证任意外部构造的 omitted 支持完整性。

非作者 Ampere 完成只读复核，在完整前驱支持的前提下未发现此次闭包和映射遗漏真实路径。复核发现收包回调内联本地状态迁移仍会清除认证，该入口待接通。正 omitted 的准备动作迁移、发送时刻因果时间传播、完整策略价值界与同策略全期限风险也仍待完成。

持久化和重放身份更新为 State v80、Proposal replay v55、在线策略 v33。本轮执行离线全特性 workspace 编译和差异检查，未运行测试。


### 2026-11-20 收包内联执行状态与条件测度共同迁移

收包端点回调现接收整个 JointTransition。真实本地执行步骤、规范命令绑定与账户风险状态更新同时作用于名义 posterior 和每个正上界 FSP retained cell，并逐步推前完整命令身份支持。映射保持时间、通知分布、财富和路径历史，核版本与最终 common facts 必须匹配，随后重算财富误差、后验 TV 界与 continuation_anchor。无法证明的映射清除相应端点资格并记录原因。

收包替换观察证据时保留实际生产核身份，hybrid 传播入口也绑定其实际核版本。没有可迁移 FSP 测度时清除端点财富、转移与路径资格，独立收包密度和历史边界证据继续保留。当前 CME FSP 支持域排除 path_risk 模型，未来扩展账户风险支持时仍需 omitted 路径的完整风险不变量。

State v81、Proposal replay v56、在线策略 v34。本轮全工作区离线全特性编译与差异检查通过，未运行测试。检查覆盖同一工作区中的并行修改。发送时刻因果衔接、含持仓及在途命令的完整策略价值界、同策略全期限风险和安全策略上界仍未完成。

非作者 Ampere 对核身份修复及内联收包迁移完成只读复核，在同源完整支持和当前 FSP 生产域前提下未发现新增阻断问题。复核未运行测试。

### 2026-11-20 准备动作对遗漏路径执行身份的完整迁移

- 输入为同一冻结 JointKernel 的 `FilteredFspEnclosure`、原始 posterior、实际 Core 准备动作及完成 canonical binding 的目标 posterior。`CommandSupport` 新增可持久化的联合 `(mode, order bindings, command bindings)` 配置集合，避免将各身份的边缘位置误当成联合可达配置。内部 seed 从所有正上界 retained cells 建立配置，hidden producer 对物理事件和命令 activation 迭代至固定点，覆盖 Poisson remainder 中任意有限跳数的离散身份。忽略 guards/rates/effects 只增加支持，超过模型容量返回 ComputeDeadline。
- 实际物理分支及遗漏配置共同调用 `commands::common_command_transport`。输入同一个 known command bundle，逐配置解析稳定订单 family、generation、ACK dependency、资源秩与实际报价。适用域沿用已发布 common bundle 合同，提交即时财富严格为零，inventory 不变，只允许声明的报价及请求预算坐标 reset。旧命令及新 canonical commands 使用相同顺序，订单空槽安装共用同一个实现。Post、Cancel、Amend、Replace bundle 使用现有动作编译路径。
- `Artifact::prepared_choice_likelihood` 是实际消费点，将完整配置映射交给 `transport_execution_likelihood`。每个 retained cell 仍走真实 `apply_prepared_choice`、canonical binding 和公共 projection。消费者校验 time/kernel、known facts、pending/unnotified 及完整 support 覆盖，再重算 accrued wealth error、posterior TV 和 continuation anchor。提交零即时奖励，因此已有 omitted 一阶及绝对财富矩界保持有效。
- 显式区分迁移语义。物理 event 不补装订单身份，activation 仅应用该命令的 result，identity receipt 保持原配置。Other receipt、completion confirmation、local phase 及 prepared bundle 按真实代码补装空槽。反例为 Amend activation 前后可能分别持有旧／新 generation，统一补装会漏掉真实配置。
- 缺少 joint configurations 的旧正遗漏证明不能认证 prepared bundle。无新增命令的直接经济 impulse 仍缺 omitted reward transport，正遗漏时拒绝。内部 support 生成归纳是完整性前提，retained coverage 单独不能证明遗漏支持完整。
- Kernel 增加 `joint-complete-execution-support-v1` 语义身份，State 83、proposal replay 57 防止旧执行语义被复用。独立源码复核由 Ampere 完成，范围为上述完整性、实际动作一致性和零即时奖励财富传播，未发现新增范围内阻断缺陷。复核及编译均未运行测试。
- 本项未闭合实际 decision-to-durable-attempt 时序、含库存／在途／UNKNOWN 的全期限反馈价值及同策略连续首达风险。其认证结果仍须由后续同 K/π/T/g 消费端建立，现有普通新增风险门禁保持 fail-closed。

### 固定 T/g 的平仓等待：消费有证的非零后验误差

`continuation_bound::flat_policy_bounds` 现在可直接验证同 K、同时间、绑定当前 posterior 指纹的条件 FSP 测度。Core 必须已核账确认平仓、无活动普通或 algo 单、无未决命令；全部正上界保留单元必须满足无头寸、无订单及无未结私有回报义务，且遗漏质量上界为零。

对该完整支持和全部平仓核账重绑定模式的流闭包，用相同 K 验证非爆炸、有界收益率及不存在可执行的无新增风险冲量。设覆盖所有可预测流切换的补偿率界为 `[r_min, r_max]`，包含停止计提的零速率。对每个支持内起始状态，至绝对 `T` 的期望增量在 `[r_min, r_max] * (T-t)` 的外舍入区间内；在此闭合域内 `g` 无剩余头寸或订单可处置。该不等式对所有归一化的条件权重均成立，不使用名义后验矩或已入账历史财富，因此非零权重、密度及历史财富误差不扩大这一未来增量界。

实际消费点为 `window` 的有限排序、根窗口决策和计算截止后的平仓基线等待报告。反例：遗漏状态可能持有尚未回报的私有成交；正遗漏时不能从保留单元平仓推断整个后验平仓。收益依赖无界坐标而只剩名义后验二阶矩时也不能使用此论证。这两种情况均保持 Unknown。该界不认证路径风险、严格经济优势、一般有仓位策略或新增 Maker 准入。独立复核待完成；重放语义为 State 84 / Proposal 58 / online v35。

### Core 反馈复核前缀

State 85 / Proposal 59 / online v36 将已提交来源序列和公开游标纳入 WAL 决策的反馈前缀。`Engine::next_work` 在该前缀发生变化时结束当前等待，而不是等旧复核期限。同一纳秒不重复提交决策；只推进有覆盖的无消息时段不改变来源前缀。反例：一笔改变 Hawkes 后验但不改变仓位、订单或执行模式的公开成交，旧调度会继续等待，新调度安排复核。若保护、核账或健康检查生效，其现有调度优先级不变。

`Event::Attempt` 只在实际完成联合状态的本地迁移后推进原决策的发送前缀；未能完成端点迁移时，不得凭 FSM 状态已变更延续 Maker 发送许可。该约束不构成预测未来发送延迟的模型，也不认证未来反馈价值和风险。独立复核待完成。

### 模型失效后的持久化保护续行

State 86 / Proposal 60 / online v37：`Event::ModelUnavailable` 同时撤销原决策和持久化撤单保护义务。`Engine::next_work` 按真实 pending 状态筛选可撤订单，并受剩余命令容量约束；已准备的保护性撤单继续走既有发送、请求预算和 WAL 路径。反例：A 单的请求为 UNKNOWN、B 单仍正常挂单且有命令容量，旧保护分支等 A 核账后才撤 B；现在可先撤 B，但不会对 A 重发或假定 A 已撤。命令容量耗尽时仍需等待真实状态释放容量。此实现不提供撤单成功、退出价值或未来风险概率证书。

### 2026-11-20 有限生成元全时间单元的区间剪枝

输入为 `FiniteResidualDomain` 从同一冻结 JointKernel 重建的有限行、固定绝对 T、实际 g 和仿射候选势函数的两个端点。每行预计算向外舍入的总跳率区间及奖励补偿率区间。以两个端点全部坐标的 hull 减去源坐标的 hull，乘总跳率后加奖励补偿率，得到该动作在整个时间单元上的保守区间。分离速率、奖励和坐标之间的相关性只扩大包围。

`Potential::rate` 先精算最有希望的区间行，再对每个剩余动作检查整个单元的支配关系。最大化仅在候选上界严格小于已保留动作包围的下界时剪枝。最小化仅在候选下界严格大于已保留动作包围的上界时剪枝。所有相交区间继续精算。每个精算行都先取自身两个端点的 hull，然后才对行取极值，因此单元内部切换面仍被覆盖。重现证明时可以直接重新计算总速率、奖励、坐标 hull 及支配不等式。

实际消费者为 `residual/finite_control.rs` 的 stationary、Euler 候选端点和整单元 Bellman residual，再由 `residual::operating_continuation` 和 BudgetLeaf 消费。候选端点只提供势函数，所有时间误差仍由 residual 校正。预算采用保留所有动作时的保守工作估计，包含额外端点评估、便宜区间和线性候选选择。剪枝不会授予额外细化步数。State v87、Proposal replay v61、在线策略 v38 绑定本次数值语义。

适用域保持有限、全观察、常系数生成元及已闭合的实际 g。此改动没有完成真实持仓、未决订单、连续首达或实际 Core 后续策略认证。合法生产动作域在该有限闭包之外仍由 `scope_gap=Unknown` 表示。若仅比较极值端点，两个动作在单元内部的切换可能遗漏，当前实现逐行覆盖全单元。粗包围汇总或全坐标 hull 的区间运算溢出时，当前动作继续逐行精算。只有精算所需区间运算自身失败时返回错误。

非作者 Ampere 对上述有限剪枝、FSP flat continuation、source progress 反馈复评和模型失效保护撤单完成只读复核，在各自声明支持域内未发现新增数学或执行阻塞。复核确认预算仅为源码工作量模型，实际耗时与分配上限尚无运行证据，且生产全域目标仍未完成。复核后补充了粗包围溢出回退精算，按最保守分支保留动作。全工作区执行离线全特性编译和 diff 空白检查，未运行测试。

## 2026-11-20 实际空仓反馈的固定终点风险消费

本项支持实际 Core 已核账空仓、无有效订单、无未决命令、无未通知义务的反馈等待。沿用当前冻结 K、固定绝对 T 与原 g。覆盖所有可达空仓模式、共同 flow 菜单、观察后重新求解与停止累计。每条连续财富率、隐藏转移财富、普通观察财富和定时观察财富必须在全坐标域逐项恒零。每个模式的冲量必须有具体新增风险分类，当前线上选择器排除这些冲量。要求完整 flow 闭包非爆炸、ISOLATED 保证金法以及可核的物理风险前缀。

输入来自真实 Core、当前 JointPosterior 与匹配 K/时刻/continuation anchor 的条件化 FSP。输出 `DecisionErrorReport.full_horizon_path_risk`，表示此前缀及实际反馈到 T/g 的全部物理边界命中的联合概率区间。有限残差、常规窗口及算力耗尽等待均接入生产函数。常规窗口可独立报告风险，即使价值续行未知。

证明使用逐路径不变性。空仓且不存在成交或命令完成事件，模式闭包保持零物理库存和无订单义务。逐项零现金财富腿排除了抵消期望掩盖随机损失的情形。零库存使 mark 财富系数、持仓年龄增量和累计方向暴露增量均为零。无现金变化时零库存 ISOLATED margin buffer 恒定。已知 Clear 前缀沿该反馈类到 T 保持所有财富、数量、年龄、暴露及 margin 边界安全，已知 Hit 前缀的全路径事件概率为一。g 在没有物理索赔时立即终止且增量财富为零。

精确算子路线对正质量物理分支按其规范化质量积分。FSP 路线对每个 retained cell 的完整分布证明上述结论，然后调用 `conditional_path_risk_bound`，遗漏路径全额作为可能命中计入一次。允许正遗漏质量产生保守非零风险区间。FSP 权重、Gaussian 均值与历史财富估计均不能代替物理风险前缀。未知前缀返回 Unknown。正遗漏质量不为零风险准入提供资格。

Readiness 消费零全时域风险、零实际续行下界和零完整 safe-policy 上界，且要求实际选择 Wait 与空命令计划，才允许该策略使用非零名义 TV/均值误差。所有物理状态具有相同零未来财富与无越界结论，因此名义权重近似不影响这一特定策略。Maker 路线继续独立检查其算子支持，并新增 full-horizon risk 必须 Ready 的消费条件。现有核账、硬风险、权限、WAL 与撤险路径仍由真实 Core 检查。

反例覆盖以下边界。零期望但非零跳跃财富无法取得逐路径零财富资格。账户空仓但历史未知无法取得 Clear。正遗漏质量可包含持仓或未通知义务，必须计入可能命中。单个 flow 安全不能覆盖其他合法反馈 flow。未识别的冲量、非空实际命令计划或缺失保证金法均拒绝该证书。

本项没有完成持仓、在途订单、非零现金腿、真实 Maker 行动统计、完整合法价量域及实际 dispatch 时间因果链的总体验收。生产 ModelRelease 文件仍未识别，整体验收继续保持未完成。Replay 版本为 62，状态版本为 88，线上策略版本为 v39。按用户要求跳过测试，编译与独立源码复核分别记录。

本次执行 `cargo check --workspace --all-features --locked --offline` 与差异空白检查，均通过。独立复核者 Ampere 对本次消费者及不变量证明未发现可确认的新增阻断问题，复核依赖既有 FSP producer 契约，未覆盖 Agent A 同时进行的 producer 修改。未运行测试与生产验证。

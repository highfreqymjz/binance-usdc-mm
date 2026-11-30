# R-003 — LocalReview 的异步消费窗口与续值扰动稳定性

日期 2026-11-30；冻结基线 50a68297e2ea783f6065109a417392abf143bb47（生产代码 4aa6d7c7 / #395）。续接 R-001/R-002，不重复其未取证研究。本记录是该冻结基线的历史审计，不能覆盖当前工作树的已批准普通经济准入合同。当前普通经济报价以优势区间正中点作为估计准入依据，完整区间保留；下界严格为正仅用于排序认证，不能作为普通报价前置门槛。关联 #110、#96、#238。状态：工作转换零消费窗口已代数证伪；冻结 CTMC 的有限时间扰动界已推导并独立数值核对；真实联合停止核的跨切面证书及实机经济可用性 NotVerified。

## 恢复与问题选择
FINAL_SYSTEM_DESIGN §§8.1,8.3,9,11：Learner 唯一搜索/求解参考策略，Trader 实时复核固定目标相对 Keep/Wait 的正优势，准备/Attempt/send 复验真实义务、账户、风险。§9 已区分 positive_marginal_advantage、positive_local_improvement 与 certified_ranking，不能把新切面的一次局部正优势冒充旧排序认证。保留共同联合核、库存格、半群、绝对经营终点、独立保护与单写者。
假设 H0：当前 LocalReview 工作订单转换可以在正发布延迟后消费，且现有单切面误差足以覆盖新市场状态。第一部分被代数证伪；第二部分没有证据成立。研究目标是消除时间退化，并确定有证据的续值复用条件，而非改变目标函数。
现场证据：旧 BTCUSDC Shadow 2026-11-29 60s 0 完整经济决策/4698 Unknown（旧版本，非本缺陷现场计数）；#394 的 40ms 决策覆盖 Attempt 是 Identification 异步决策身份问题，不是本轮 LocalReview 已部署测量；#395 I/O pressure。未访问东京，无实际普通工作转换发布成功/消费延迟分布。R-001 仍可能先阻止发布，故不能声称本缺陷已经造成实际损失。

## 源码事实（固定基线）
- engine.rs:2414–2419：review_end_ns=min(source_ns+configured duration, certified_until, Funding limit)；随后 review_duration_ns=review_end_ns-source_ns。2614–2619 写 LocalReview 同一 review_end_ns；2628–2653 将上述 duration 传入 working_transition；select.rs:1174/1178 原样写 Transition/Keep。
- engine.rs:3645–3659：deadline=min(LocalReview.review_end_ns, control.valid_until, model.expires, funding_limit-1)；只有 now+transition.review_duration_ns<=deadline 才选择 Transition；4155–4166 apply_decision 再要求 now+原 duration==record.review_ns。设 source s，end e，d=e-s>0，consumer c>=s。c+d<=deadline<=e => c<=s。任意正逻辑时钟延迟即不可能。若时钟没有推进、切面不变，形式上可能同一 source 消费，不声称任何物理延迟必然改变逻辑时钟。Keep 的完整竞争排序亦要求 now==published_at_ns 且切面及 duration 相同（3681–3688）。空簿 Post 可截短到 deadline（3670），不受同一原 duration 条件，仍受其他资格约束。
- engine.rs:3774–3781 LocalReview cut hash 必须完全等于 working_transition_cut。4854–4861 包括 book epoch/seq/receive、ticker/trade/reference、Mark/Funding、health/q/cash/headroom；4886–4889 再包括 execution signature 和队列状态。仅元数据变化也足以拒绝；hash 是来源身份，不是经济距离。3757–3771 active_identification_scope 将这一临时失配和执行识别不足合并为 not ready，故存在重新探针风险，不声称已发生。
- engine.rs:2508–2518 明确 residual 仅是一段 stopped review，不外推整个 mandate；inventory.rs:755–757/2397–2451/2630–2649 原始核 residual 是单来源 remaining 的逐库存 hull。snapshot.rs:608–615 校验残差与 model_error、来源和 hash；1150–1156 验证最终值与决策身份。不能删 hash 后直接复用旧 residual。FrozenRenewal 已有全期限更强证据合同，不另建第二求解器。
- select.rs:1293–1365 live_action_advantage 已重新构造真实当前公共/执行分支，用共同参考值 paired_score_difference；1369–1551 再验实际可达库存、合法性、正优势；1499–1503 已有降级为 positive_marginal_advantage 的语义。优先复用此计算，不能直接改成缩短时长而不重新匹配 Horizon 命令统计、未决分支、Funding、时间支持。
- engine.rs:4236–4244/4864–4883/4729–4734/4778–4817 prepared command 另有精确 prepared_working_cut、证书、当前 publication 及风险复核。它是另一段 (decision->send) 的有效性，不能因本轮修 publication->decision 而删除。需要分层记录；允许 send 跨事实必须另有真实实时复核/可证明界及 durable-before-send，未批准跳过。
 
## 数学：固定参考 CTMC 的可证明扰动界
在同一有限库存格、同一固定参考策略、同一剩余期限 h，使用行生成元 L0,L1，标量奖励流 r0,r1 与终端 b0,b1，H_i(h)=exp(h L_i)b_i+ integral_0^h exp((h-s)L_i)r_i ds。标量为当前固定约束权重下的价值；真实多分量误差须逐项传播，不修改权重。令 E=L1-L0, delta r=r1-r0. H1-H0 满足
D'(h)=L1 D(h)+ E H0(h)+delta r, D(0)=b1-b0.
因 exp(t L1) 是行随机矩阵、无穷范数收缩，
||D(h)||inf <= ||b1-b0||inf + integral_0^h ||E H0(s)+delta r||inf ds.
H0'(s)=exp(s L0)(L0 b0+r0)，故
||D(h)||inf <= ||b1-b0||inf + h||E b0+delta r||inf + h^2/2 ||E||inf ||L0 b0+r0||inf.
更细 E H0(q)=sum_{j!=q} E_qj (H0(j)-H0(q))，可复用相邻库存差和已有 band/range 查询，而不依赖价值常数。以上仅对两冻结生成元及固定策略成立；非齐次变化需全域的逐时 E/r 界；跨 Funding 切点分段并加对应边界差；模型/策略/可达域变化要独立核对。不能用瞬时盘口距离或当前 Hawkes 强度差假冒未来完整生成元误差。

## 原始 stopped review 与动作比较
令每个动作共享评价终点规则，K_a 为包含停止时间、净成交、Mark/Funding、剩余订单和未决义务的联合后继概率，R_a 为同一账本/资源奖励。令 A_a(H)=E[R_a+H(X')]-E[R_b+H(X')]（如用单位时间优势，需按实际代码分别处理共同频率或比率的严格正分母）。若当前核已实时重新计算，仍有真实续值相对参考误差 e，||e||inf<=B，则
|A_a(H+e)-A_a(H)|=|(K_a-K_b)e| <= 2 TV(K_a,K_b) B <=2B。
TV 定义为 1/2 L1，包含时间及后继联合状态；如果已知误差振幅 osc(e)，则 <=TV*osc(e)。核误差自身的上界为 TV(K,Khat)*osc(G)（已在设计 §7.2），即时奖励另计；共享公共行可消去已证明的共同部分，不假定独立。若 lower Ahat > B_error 才保留严格正优势。对比两动作时共同常数误差消去；不能只减 B 一次。若使用不同随机时间分母，不能直接使用该净额界，须通过各比率区间或实际共同分母传播。
原始 Bellman 残差 d(t,x)=E[R+H(t+tau,X')]-H(t,x)。沿真实参考策略直到 T，对 d 求和取期望（适用可积、无 Zeno、完整后继及终端），可望远镜得 V-H=E[sum d + terminal error]。单切面一次残差为0 不证明所有后续状态残差为0。例如两步确定性过程，第一步 reward=0、H=0、第二步 reward=-1，第一步 residual=0，但总真实 V=-1。现有 LocalReview 是一次 stopped review，不应凭这点宣布全期续值准确；跨切面证书必须对实际联合核/合法动作域/后继时间和参考策略有独立 uniform residual 或可积预算。只有参考代理目标（共同 H 固定）时，可以准确比较该代理目标，但不能冒充真实 continuation 的经济优势/全期限保证。
 
## 最小独立数值实验（实际 container Python scipy.linalg.expm）
1. 整数纳秒 s=10^12, d=100000000ns, e=s+d。延迟 0,1ns,1us,1ms,10ms,50ms 原条件分别 True,False,False,False,False,False；剩余时长分别100000000,99999999,99999000,99000000,90000000,50000000ns。缩短窗口只是必要条件，不是证据。
2. 7状态 q=-3..3，向上跳强度 a*max(.1,1-.18q)，向下 max(.1,1+.18q)，边界禁出；r=.002-.001q^2，b=-.003|q|。a0=1；a1=1.01,1.05,1.2,2。用 augmented matrix expm 直接求冻结价值；D0=||L0 b+r||inf=.004。16组 h=.05,.25,1,5秒均满足上式（r,b相同）。数值（实际误差 / 上界，USDC 为构造奖励单位）：
|a1|h|actual|bound|
|---:|---:|---:|---:|
|1.01|.05|.00000235|.00000246|
|1.01|.25|.00001230|.00001540|
|1.01|1|.00004856|.00010780|
|1.01|5|.00011740|.00177100|
|1.05|.05|.00001173|.00001232|
|1.05|.25|.00006143|.00007700|
|1.05|1|.00024046|.00053900|
|1.05|5|.00055322|.00885500|
|1.2|.05|.00004690|.00004928|
|1.2|.25|.00024453|.00030800|
|1.2|1|.00092607|.00215600|
|1.2|5|.00174559|.03542000|
|2|.05|.00023362|.00024640|
|2|.25|.00118737|.00154000|
|2|1|.00364564|.01078000|
|2|5|.00788896|.17710000|
Reproduce: L=zero 7x7; set offdiagonals above, diagonal negative row sum. A=zero 8x8; A[:7,:7]=L; A[:7,7]=r; V=(expm(h*A)@[b...,1])[:7]; bound=h*max(abs(E@b))+.5*h*h*norm(E,inf)*max(abs(L0@b+r)). Assert actual<=bound+1e-12. Floating-point experiment is numerical cross-check, not certified outward Rust arithmetic or real market simulation. For a1=1.05 and h=5 bound ~16x actual: blindly using global bound can kill economic edge; shortening horizon may be useful only within actual evidence and same endpoint semantics. No new fixed cutoff recommended.
3. Exact two-state counterexample: K_a=(1,0), K_b=(0,1), e=(-B,+B); advantage error=-2B, so subtract B only is unsafe. A common additive e=(B,B) cancels exactly. Tests not real PnL.

## Literature
- Mitrophanov (2024), The Arsenal of Perturbation Bounds for Finite Continuous-Time Markov Chains: A Perspective, https://www.mdpi.com/2227-7390/12/11/1608 (finite-time generator sensitivity, time dependence).
- Perturbation analysis of inhomogeneous finite Markov chains, https://www.cambridge.org/core/journals/advances-in-applied-probability/article/abs/perturbation-analysis-of-inhomogeneous-finite-markov-chains/53C885C79D0E5467EB678667A70C5ADC (time-inhomogeneous sensitivity).
- Perturbation theory for Markov reward processes with applications to queueing systems, https://www.cambridge.org/core/journals/advances-in-applied-probability/article/abs/perturbation-theory-for-markov-reward-processes-with-applications-to-queueing-systems/418639DD06032EF07077F5C35ECA1116 (finite-horizon rewards under transition/reward perturbation).
These support direction, not proof that actual Hawkes/FIFO stopped kernel is CTMC. Above derivations independently obtained; no RL, training or simulation strategy proposed.

## Research decision / Codex contract
A retain exact cut + original duration: zero post-source logical-clock window, reject as asynchronous liveness contract. B delete hash / arbitrary TTL / directly truncate and reuse old score: unsafe, reject. C separate provenance from current applicability, use actual absolute end, recompute fixed target under a valid remaining interval and a properly certified reference continuation: approved limited design direction. D whole Trader re-solve/replace inventory model: no evidence needed, reject.
1. Fix timing contract end-to-end: distinguish source time, install/use interval, review duration domain, absolute continuation endpoint and per-command send deadline. Transition admissibility uses a currently supported positive duration fitting all deadlines; apply_decision and send consumer agree. To shorten original review, must construct current joint rows and verify actual duration-conditioned command/exit/remaining path evidence. If none, request Learner refresh and return Unknown. Do not extend authorization, Funding or model validity. Keep ranking proof exact to original domain; only claim marginal advantage when new domain supports it.
2. Preserve exact source hash/watermark, snapshot identity, actual order id/generation/filled, model/authorization/rules, hard risk. Separate current applicability from source identity. Do NOT remove economic_control hash until valid continuation transport certificate exists; no fixed ms/ticks/% tolerance. Candidate proposed domain must cover true remaining time/lattice/geometry/funding/terminal and original stopped-kernel residual, not only frozen CTMC perturbation. Reuse existing live_action_advantage and interval propagation; derive per-component bound or uniform stopped residual. Unavailable evidence => Unknown. The historical lower-bound admission rule is superseded by the approved ordinary economic contract, which admits on a positive advantage-interval midpoint while retaining the full interval. No second engine or new global search.
3. Separate mature execution evidence from temporary publication/cut unavailability; do not automatically grant new identification authority on staleness. Preserve existing independent authorized exploration when actual evidence missing and hard safety permits; protection always independent. No silent bypass of operating qualifications.
4. Keep decision->send fence untouched unless separately proven current exact economic and safety revalidation. No blanket relaxation of prepared_working_cut, no stale send, no modification of authority or WAL.
5. Frozen-baseline acceptance notes: same source with +1ns clock, unchanged facts, sufficient synthetic mathematical evidence for shorter review => nonempty valid window; otherwise Unknown. Changed book sequence with identical economic features can reuse only with proven domain. Unsupported duration/price/queue, changed order generation, risk breach, Funding crossing or expired model blocks ordinary send. The historical lower-bound rejection criterion is superseded by the approved current contract: ordinary economic admission uses a positive interval midpoint, retains the full interval, and does not claim certified profitability. Tokyo target age, rejection stages, residual widths, delay, CPU and realized PnL remain field-verification items. No increase of risk or heavy frameworks.
Next evidence: current read-only publication/installation/decision/send timestamps and cuts, review_end, chosen duration, time-conditioned command evidence and rejection counters, current reference values/spans and one real matched live kernel comparison; if R-001 still blocks publication record first missing component. No need to rerun public research or full market data. Real model perturbation support, stopped kernel cross-cut certificate and actual economic benefit remain NotVerified.

## 2026-11-30 实现与现场取证

源码 `d97bbe3b2e2bb431cc7f76873db77abc04ab4ece`，分支 `r001-clearance`。

Learner 保留来源切面，Trader 在绝对截止前为实际操作、挂单几何及其他并发单选择有证据的复核时长，并用该时间重新构造 Keep 与动作分支。选择及采用阶段使用同一截止计算。完整排名仅在原切面与原时长有效。成熟执行证据独立于控制发布的新鲜度。

跨时刻 LocalReview 已实现一个可证明的有限域。全库存格均选择等待、官方 Mark 的支持仅有一个价格原子、期间无 Funding、资本时间评分权重为零，并且各库存格的终端值加等待保证金时间均落入既有库存参考包络。此时等待评分仅由同一绝对终点的终端处置决定。生产者与安装端均核对该合同，Trader 核对经济输入摘要并按库存分别计算两个终端评分之差。实际命令、排队、剩余义务和发送前检查保留。一般变化 Mark、非平凡库存报价策略或未经证明的经济输入变化仍要求新来源切面。东京没有控制安装，实机延迟、可复用窗口、优势及收益均为 NotVerified。


## 2026-11-30 本地实现增量

Trader 的 LocalReview 适用性现在单独核对逻辑时钟和来源身份。同一发布逻辑时钟下，原 cut 可匹配，或不同 cut 由完全相等的规范化经济输入摘要复用；该摘要绑定盘口深度/覆盖、市场状态、价格数值、Funding 数值、库存/现金/健康金额、执行签名、未决命令额度、venue sweep 与执行订单。来源 sequence/receive 元数据不参与该摘要。跨时钟只允许命中独立静态 Wait 覆盖证据，且继续核对快照 TTL、账户/市场输入门控、Funding、报价硬规则及发送前持久切面。该路径不运输 stopped residual 到更晚时钟，也不构成一般市场扰动证书。调用链和摘要字段静态审阅完成，测试/编译与实机验证未运行。

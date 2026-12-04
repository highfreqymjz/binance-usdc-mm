# 当前实施交接（非设计文档）

唯一设计及数学/经营验收见 [FINAL_SYSTEM_DESIGN](FINAL_SYSTEM_DESIGN.md)。任务边界见 #406–411，#485 协调集成并汇总证据。此页记录进度与阻塞。

## 2026-12-04 #696 K6 草稿与 main 36899708 同步

- 合并 #689 队列覆盖的原子发布接口，保留本分支原有 Poisson 夹具。全特性工作区编译通过，库测试 96 项通过，跳过此前超时的日历端点用例。
- 独立复审发现：完整周期日历仍用旧的 `cancel_thinning × 变差`，没有读取内核为按组均值求值发布的绝对误差 `thinned`、`thinned_fills`。需要完成生产消费及反例回归后再合入主线。

## 已知模型约化（RepresentationError，部署前报告必列）

- **新 Post 的队列位置按决策切面的显示量取，应答延迟 s_P 内同价位新到达的挂单不在模型里。** 真实订单在 s_P 才入簿，这段时间里新挂到同价位的手排在它前面；模型订单从切面起就在队尾，不受它们影响。公开事件只有成交和触价变化，没有已识别的同价位到达律，队列表也不跟踪位置之后的手。这一差别不属于数值误差，`TruncationError` 的各项都不计它（kernel.rs 该类型的文档写明）；闭式小模型上的量级见 `docs/handoff/k6_time_method/post_touch.py`、`.out`（到达 20/s 时两律全变差 4.7e-2，超过只计成交吃到本单与己侧触价变化的界 2.9e-2）。它随 s_P 和 s_P 内的到达量趋于 0。
  - 待办（未做）：Learner 从自有 Post 记录「决策时显示量」与「应答时前方手数」，得到多出的前方手数的经验律；界 = 其期望 × 队列表相邻位置之差。没有这个经验律之前不编到达率常数。

## 2026-12-04 K7 动作差误差与标签（#678、#682、#689 已合并）

- 已合并（#678）：两侧后续成交联合尾取 Fréchet 可行支持（`JointTable`）；价值读数按每个相邻库存对自己的 D_k 计 Σ|w|D_k，新增一张单时与被比较方案共有的读数相消；新增一张单的候选在同一 θ 下求 Σ J·(B_a − B_0)；按对侧成交分布折叠 V（`Fold`）。
- #682：ε_num 只含同一声明模型下的数值误差，分两项：价值读数（含每手余单在途窗口所读应答律的稀疏误差）与命令状态份额。参考漂移（`OrderingCheck::largest_projection_error`）不进 ε、不作全局门。在途命令份额按条件律 min(1, 2D/s_min)。新 Post 的拒单回执尾加 d₀×最后回执时间。
- 证书：`PointValueStrip::proved_step_error` 对窗口内每一对都有值时 ε 取严格界，否则为经验估计；经验为正不标 `positive_economic_advantage`、不发单，经验为负不报 `no_positive_edge`，二者都记 `numerical_unresolved`（omission `empirically_positive` / `empirically_negative`）。main 上证书目前为空，所以普通报价单一律不发。
- 持有表只读（#682 之后的 PR，分支 `claude/k7-held-continuation`）：决策线程读 `queue_continuation_held`，不再调用 `queue_continuation_covering`，不解续延。在簿订单与在途代的位置在入口登记（`request_queue_cover`），候选新单的位置只在该价格行真的被估值时登记；持有表之外的数量不估值，整行都在表外记 `prices_uncovered`，部分在表外记 `prices_support_capped`，都写 omission。自由在簿订单超出持有表时，后台解未做完前返回 Unknown 等待，后台解到预算仍不够才走保护撤单。无持有表（WAL/检查点读回的律）时登记律自身的 `position_limits` 并返回 Unknown。
- 估值失败带类型：`Unvalued { cause, reason }`，`Cause` 为 Model / Coverage / Numerical / Budget，没有从裸字符串的转换，每个失败点在发生处写明原因。Coverage 记入 `search_incomplete`，Numerical 记入 `numerical_unresolved`，`model_unidentified` 只剩缺律和跨闭类差分。序列化无改动（`prices_unknown` 仍是 Model 与 Numerical 两类行的合计）。
- 额度续值表：`QuotaTable::solve` 的速率项 E[(A − m)⁺] 改按排序后的后缀和一次二分读出，积分方法与容差不变（数学上相同，浮点求和顺序不同）。本机无单场景 P50/P99 83.1/84.9 → 34.4/35.9 ms，计数不变（4 行、1357 个数量、0 定号、828 误差内）。改后采样占比：V 读数 18%，行内两侧循环 17%，队列逐手律 13%，额度表 11%，两侧联合表 7%，分配 5%。
- 基准（`docs/handoff/decision_latency`）在首次决策后按 Learner 的入口补解登记的深度；计时段内 `queue continuation:` 求解 0 次。resting / inflight 两个场景在当前 main 的参考下基准线读到跨闭类差分，整个决策 Unknown（0.18 / 0.23 ms，没有估值），不是有效延迟数字。
- #690 应答律误差：发布表与未稀疏化模型的数值比较使用生存下界 Ŝ−T。模型与证据的统计比较使用 Ŝ−T−R，只影响 `ranking_unproven` 和 `statistical_error`。无发布条件律的在途读数记未识别。在途支付的条件 CDF 界乘各窗口到未答原子的支付总变差。拒单回执尾保留显式未答质量及其等待成本，有限区间的 CDF 校正只用 T。静态核对，未编译或运行测试。
- 表外路径的可执行检查（基准参数 `thickbook`、`resting deepqueue`，检查不过则进程非零退出）：发布后盘口两档变厚时，首次决策不解表、2 行记未覆盖、2 行记截断、`search_incomplete` 为真、`no_positive_edge` 为假；后台入口解完后下一次决策 0 行未覆盖、4 行全估值。在簿订单的队列信念超出持有表时首次决策 Unknown 等待，后台解完后下一次决策不再等待。等待只由这张单自己所在侧与深度的欠解决定（`QueueServiceLaw::cover_owed`）：欠解结束后解到了就正常估值，没解到就保护撤单，另一张单的等待不拦这次撤单；等待期间基准线 Keep 读不到这张单余单的价值，两侧都没有参照，决策返回 Unknown。
- 未完成：额度续值表仍是决策线程上每次决策一次的积分（τ 每次不同，不能跨决策复用同一结果；要挪到后台需要按 τ 发布轨迹并改序列化）；无严格证书时不能在保持标签不变的前提下跳过估值（`model_unidentified`、`search_incomplete` 和经验 Â 都来自估值本身）；两侧都有单时 Cancel/Amend 受基准 Fréchet 宽度限制证不出正优势，需 kernel 发布联合律；「在簿订单还没有队列律」仍让整个决策 Unknown；在途窗口之间按线性读的插值误差未计入 ε。

## 2026-12-04 收尾存档（main a9d84bf8；未部署，Trader 停机）

维护者要求收尾，各会话已停手。以下是停下时的真实状态。

**main 上已有（合并前均在负责人会话跑过全量回归；改动大的做过独立只读复审，阻塞项已修）**
- #677、#678、#680、#682–#688、#691–#694：K6 误差按线性拆分（系统残差进远场、层内只计瞬态部分）；内核队列日历改分段对数时间 Chebyshev–Lobatto 配点，节点括号求解删除；SMDP 用逐后继持时矩 (I−P)b=r−Mg 与 M-矩阵超解认证；SMDP 与日历同口径计入 Post 应答延迟；条件时间律随 QueueServiceLaw 发布；应答律离散化拆 thinning / resolution；后退结束时间矩 S_R；报价闭类 Dobrushin 支删除；K7 双侧 Fréchet/Monge、同 θ、带符号动作差误差、去掉 ε_a 门、在途命令条件律、经验/严格分开；后台队列覆盖求解在 serving 轮跑、新律继承登记深度。
- 版本：STATE 179、SNAPSHOT 72、MODEL 39、CANDIDATE 26。

**协作者直接合入、负责人未复审**
- #689（决策线程只读持有表）连同提交 7424a641（Publish completed K7 queue coverage atomically，改 kernel.rs / select.rs / engine.rs）：负责人对合并后的 84523071 跑过全量回归（通过）；#689 自身此前的独立复审意见由 k7 修过，7424a641 未复审。
- #690（ε 只记 thinning，resolution 只进排名标签）连同提交 2c9ec030：未复审。

**草稿 PR（未完成，勿合并）**
- #696 内核整栈：未截断表改读极限表、截断误差三处收紧、应答律保矩抽稀、Post 触达收紧。可编译；未跑回归、未复审；基于 7f5d4786，需合上 main 解冲突。作者复测 t1h / t7d：inconsistent_laws 0。
- #697 单位结算响应直接解 Φ=KΦ：独立复审数学无阻塞项；测试 `a_unit_response_stays_in_its_band_and_a_line_does_not` 曾因步数爆炸耗尽 2^30 预算，最后的修复提交未验证。
- #698 分布读读取侧与设计说明（DISTRIBUTION_READ_DESIGN、SETTLEMENT_SUPERPOSITION、RELATIVE_ERROR、MARKET_CORRECTION_DESIGN）：未接入内核。
- 其它远端分支：`claude/k6-strict-remainder`（严格余项推导与小模型，四块证书全过）、`claude/k6-certificate-prototype`（生产切面原型：证书值为经验估计的 0.83–0.89 倍，表 A 两侧约 18 s）、`claude/k6-kernel-windows-on-law`（逐点在途窗口）、`claude/k6-answer-truncation`（未展开重发余量拆到数值一侧，WIP 未编译）。

**B 组（合成切面）停下时的数字，决策均为 Baseline（不下单）**
- t7d paired（21 笔结算）：读窗值误差 1.39——起点用无收缩的平凡界，每过一笔结算加 0.0586；远场相邻差 Σ|ΔD|ρ̄ 3.8e-3（撤单三项在夹具里全是 thinning；去掉后的诊断值 1.6e-5）；结算带 0.19（要求约 2.5e-5）。
- t1h：值误差 3.05，最大相邻差误差 6.11；主导是内核截断律的 Post 触达项（#696 收紧后 mass 0.88–1.0 → 0.11–0.27，未在合并栈上重量）。
- 决策 P50 约 72–87 ms（目标 5 ms）。

**部署前仍缺（按影响排序）**
1. 边界层误差：结算层每层约 0.01–0.09、21 层相加，远超目标；已试的各项（压局部残差、分布读、线性叠加）都不足以单独到位，尚无确定能走通的路。若在现行口径下到不了，需要维护者对口径作决定。
2. 严格证书：所有发布 `proved=false`。表级证书方法已验证，生产实现未开始；周期级还需：行质量与时间矩的界、未截断表改读极限表（#696）、截断周期记账项的单调性证明、终端飞行两处近似的证明、逐点窗口的证书。清单见 `claude/k6-strict-remainder` 的 STRICT_PATH_INVENTORY.md。
3. R3 §9 市场状态修正未实现：参考永久沿用切面时刻的 Hawkes 激发。设计稿 MARKET_CORRECTION_DESIGN.md（#698）。
4. 已知模型约化、目前无任何项在计：新 Post 的队列位置按决策切面的显示量取，应答前同价位新到达的挂单不在模型里（闭式核对：加 20/s 到达后全变差 4.7e-2 超过收紧后的界 2.9e-2）。待 Learner 记录「决策时显示量 vs 应答时前方手数」后给界。
5. 在途窗口表 K_τ 仍是行均值近似，与逐点口径在 300 ms 处差 5.8e-2，无误差界（逐点版本在分支上）。
6. 决策延迟未达标；#409 跨 cut 依赖增量未做；两侧都有单时 Cancel/Amend 因基准的 Fréchet 宽度证不出正优势（需内核发布两侧联合律）。
7. #408 十场景基线、§17 逐行核对、部署前报告均未做。

## 2026-12-04 首批主线整合（基线 36899708，#485）

- #409 K6/K7：`InventoryValues::point_strip` 在决策中借用参考节点、价值矩阵及 Funding 数据，保留同一相邻差和误差算法。`QuotaTable::cost` 的极小 Poisson 尾使用向外舍入的正上界，并由现有优势计算消费。持久化格式未升级，现有 RK4 额度积分仍在前台。
- #650：现有交接离线夹具注册为 Cargo example，保留默认 200 次，零样本在准备数据前返回错误。仅用于本地热点定位。
- 独立源码复查通过。库测试 89 项通过，`collocation_carries_the_horizon_atom_across_its_segments` 在 #700 离线复跑 90 秒未结束，批量测试跳过该用例。运行 `cargo run -p mm-core --example decision_latency -- 0`，确认退出码 1。
- 待整合：#695/#700 的跨切面剪枝仍需移除热路径哈希并验证上界等价。#700 的 K8 标签须补非成交终点覆盖和 Amend 旧代归属。#696 仍需将保矩抽稀的绝对误差接入日历，#697/#698 仍缺测试或生产接入。现场验证归 #408。

## 2026-12-03 晚 K6 时间方向数值法修订（本地负责人接手后，main 079bbaef）

- 云端线程已停，本地负责人会话接手；子会话 k6（#677，calendar/inventory/kernel/transient）与 k7（#678，select）在途。未部署，Trader 停机。
- 结论：B 组全 Wait（D≈105）和结算前不可判是同一根源，即队列日历在时间方向只有一阶精度（节点上下括号），加上“质量误差 × 值域”逐周期累加。
- 已定方法（FINAL_SYSTEM_DESIGN §10 新增段、#407 正文 P0 A 新增条）：对数时间配点 + 事后残差严格界；日历误差按分部求和定价；远端外推用极值原理。`transient.rs` 报价闭类 Dobrushin 支有反例（只合并状态、不合并时钟），删除；永久 Wait 吸收支保留。
- 证据只在小模型上（`docs/handoff/k6_time_method/`）：括号 37 节点半宽 0.161；配点 32 节点真实误差 2.2e-5、严格界 1.3e-4。真实内核未实现、未量。
- 实施顺序：#677 修复阻塞项（window_range 定价无效）后合并 → 内核一张表先与括号对照 → 推广到全部表、在途窗口、原子分段并删除括号求解 → 日历配点与极值原理外推 → bench（B 组 D、不可判占比、冷启动）。
- #678：对侧成交分布折叠等三项加速后 resting P50/P99 13.9/14.9 ms、inflight 8.8/9.0 ms（本机 4 核，低于 main 的约 54/39 ms P99）；回归未执行（子会话权限拦截），跨 cut 增量未做，合并前由负责人跑测试并复审。

## 2026-12-03 R3 定稿与集成状态（源码基线 6ef86395）

- main 已合入 #624、#627、#632、#637、#656–658、#661、#662。C8 的拒单上界已修正独立性近似。各生产消费者仍须按定稿核对相关性、时钟、概率质量与正优势。
- Claude/belugaming 负责集成。下表为 2026-12-03 核对的工作 PR 与作者，配对 PR 由负责人协调同一调用链的写入和复验。

| 集成次序 | 工作 PR 与作者 | 待验收的实际消费者与阻塞 |
|---|---|---|
| M1 条件核 | [#659](https://github.com/highfreqymjz/binance-usdc-mm/pull/659) belugaming、[#664](https://github.com/highfreqymjz/binance-usdc-mm/pull/664) 仓库维护者 | 联合截断及误差、相关触达和局部拒单支持进入真实核；可用无单参考可评首个 Post 周期 |
| M2 有限期参考 | [#660](https://github.com/highfreqymjz/binance-usdc-mm/pull/660) belugaming、[#663](https://github.com/highfreqymjz/binance-usdc-mm/pull/663) 仓库维护者 | 实际周期未尽责任、Funding、请求额度、动作差误差和自适应日历；无证外推待移除 |
| M4 执行反馈 | [#638](https://github.com/highfreqymjz/binance-usdc-mm/pull/638) belugaming | 概率质量、唯一成熟标签、水位及真实评分前消费 |
| M3 实时曲面 | [#639](https://github.com/highfreqymjz/binance-usdc-mm/pull/639) belugaming | 去掉零拒单率代理及 Wait 参考门，核对在途、完整 Keep/撤改、预算内选择及终态补单 |
| M0、M5 与退役 | #409、#410、#411，由 #485 排定写入者 | CPU/steal、可达域及共享表；全部资本消费者统一 K4，继续执行已用额度及保护；接管后删除旧入口与兼容解码 |
| 同版验收 | #408，由负责人协调并经维护者批准 | 数学与源码、完整决策 P99≤5 ms、同版接管、真实在簿/补单、费用/Funding 与净财富均待证 |

#650 仅用于定位热点。#396 建议退役，#564 待确认有效消费者接管后退役。工作 PR 及本次文档定稿均不作为同版生产通过证据。下一步先核对 #659/#664 在当前主线上的集成差异，沿 #485 汇报实际结果。

## #409 §16.3 自适应后台预算

- 参考求解各阶段按本线程实测 CPU（`CLOCK_THREAD_CPUTIME_ID`）分配剩余墙钟，不再按墙钟秒：墙钟里包含为前台让位、被 hypervisor 偷走和被其他线程抢占的时间，都不是该阶段自身的需要量。`StageMeasure` 同时公布墙钟和 CPU，读不到 CPU 时按估计量分配。快照版本 67、状态版本 173。
- 阶段被时间或资源截断但已发布的求解，按各阶段 CPU 除以完成份额推出整趟需要量下界（`ReferenceSolveReport::cpu_need_ns`）。后台准入用它，不再把截断那次实际用掉的 CPU 当需要量。`learning.background.kinds.<类>.need_cpu_ns` 公布准入所用需要量。
- 可得速率加上 cgroup `cpu.max` 配额（层级中最紧的一层，按实际 CPU 消耗计，不按客体时间计）。配额不够时原因记为 `cpu_quota`，并公布 `cpu_quota_cores`。原有 steal、前台、积压、内存与 deadline 的分别归因不变。
- 单元测试覆盖阶段按 CPU 分配、截断阶段外推、整趟需要量、配额与 steal/前台/积压/deadline 归因。同版现场 NotVerified。

## #659 联合拒单与未决占用复核

- #407 K3/C8 参考侧联合排序（叠在 #659 上的新分支）：参考周期按复核首行拆成「接受后的条件周期」，拒单单列（回到原库存、一次请求、保证金持有到回执）。接受质量按行做 Fréchet 分配（每行不超过 π_r，总拒单质量在支持内），拒单回执时间取应答时钟中质量为 ρ 的任一部分；参考 SMDP 在当前 (g, b) 下取最坏分配（行和时间两组按成本排序的贪心），策略评估迭代到最坏分配不再下降，改进、发布和次优比较都用最坏律。拒单支持非单点时不再报 Unknown；回执可能无时间且等待成本为负时仍为 Unknown。各行直接取队列续表自己的首步(`row_step`)，单元测试核对各行按 π_r 加权之和与整周期一致(1e-12)。日历截断在拒单支持下端按乘积形式求解，另加误差项 (8) 覆盖接受与成交的任意联合律，#660 的有限期传播读这一误差；拒单支持非单点时截断也照常求解。发布后的有限期优势检验在有限期值 (V(now), ∂V/∂t) 下重新取最坏分配：各行接受律按自身后继与时长计总值，拒单为一次请求回到原库存、每秒等待按持有收益与保证金减本状态 ∂V/∂t 计，目标对分配线性，贪心即下确界(随机可行分配单元测试核对)。已跑全部测试。
- #407 K3/C8：参考与 Live 优先从相同的滚动决策样本读取 Post 结果。已接受、已拒绝和放弃时尚未确认结果分开计数，拒单支持把未解析结果留在区间内；历史模型保留原解码路径。完整参考周期把对齐后已闭合的拒绝回执时钟计入原库存持时、持有收益和保证金秒。缺失拒绝时间仍可使完整周期保持未决。联合约束的经济排序尚未接通。
- #407 K3/C8：参考日历截断按实测拒绝回执累计分布将最终拒绝的 Post 送入已结束分支。截止仍未收到拒绝回执的质量留在运行中，在原库存计截至截止的持时与保证金秒，并单列未答拒绝质量。退出向量只投影该质量的库存，未建模截止后的命令义务。完整参考周期的等待成本和 Live 的联合排序仍待接通。
- #407 K3/K6：截断周期输出请求计数误差界。初始 Post 确定计一次，周期内 Cancel 和授权到期时追加的 Cancel 共用最多一次的约束。#660/#663 的有限期价值传播还没有接入该误差项。离线编译检查通过，未运行测试。
- #407 K3/C8：Learner 在同一批成熟 Post 样本上保留真实拒绝回执的累计质量。应答总质量的下界取全结果时钟与接受、拒绝两条经验子分布之和中较紧的值，供参考扫描的拒单支持使用。无时间戳的结果仍留在未解析质量中。旧模型缺少此字段时沿用既有解码路径。Live 对拒绝、未决和已在簿分支的经济传播仍待接通。
- #407 K3/C8：参考扫描在冻结切面内共享一次拒单支持计算。若有候选缺少可估值的周期或扫描覆盖不全，保留已求值的参考策略并报告 `UnresolvedQuotes`，不报告策略已证明无改进。联合经济排序仍未完成。本地 `cargo check --workspace --locked --offline` 和 `git diff --check` 通过，未运行测试。
- #407 K3/C8：基于 #659 `64f172b5` 及 #664 `90347de8` 的本地审查分支，拒单支持增加共享应答时钟的分割上界。每个分割只计一次同一份未应答质量，等时事件保留在支持中。Learner 从已提交的写驱动时钟检查记录取实测 RTT，并以此提供零自身样本时的基础应答分布。该代理假设适用于应答时钟，需要前瞻核对；不提供拒单率或单程生效时间。新成熟 Post 的成功及拒绝应答另生成全结果经验分布，缺失时间留在未解析质量中。拒单上界已读取上述时钟，参考周期和 Live 联合经济排序仍待接通。此改动未合并。

## 历史现场与源码证据 2026-12-03（负责人交接）

现场报告基线 main [116e1249](https://github.com/highfreqymjz/binance-usdc-mm/commit/116e1249)。Trader 已停：02:30:51 UTC 因主机 CPU 额度耗尽（steal 75–80%）公共行情积压、重连超预算自行退出，Watchdog 接管并平仓；持仓 0、无挂单，净财富 49.68 USDC（当晚起点 49.78）。在同版源码合格且额度恢复前不再启动，启动前先向维护者报告。

**历史偏离与当前修复状态（#619 已合并，实际消费者仍待验收）**

| PR | 偏离 | R3 条款 |
|---|---|---|
| #609 | 空侧在净改善不为正时也强制发单；删除经济 Cancel 候选 | K7「普通动作仅在净改善为正时取赢家」「负 Edge 不刷量」；动作域含 Cancel；§0 禁止强制交易 |
| #614 | 加仓方向固定取最小量 | K7「不按固定价差/手数/资金百分比裁剪」 |
| #611、#612、#613（部分） | 无私有证据时以区间上端、0、Post 延迟作点值 | K8、§14「不从支持造点预测」「基础规律缺失则诚实报告」 |
| 流程 | 当晚十余次部署寻找未实现逻辑，耗尽 CPU 额度 | 本页「不要先部署阶段模型以寻找尚未实现的数学缺陷」 |

**已合并、方向与 R3 一致，但同版现场均 NotVerified**

- K7 共享价量扫描 #598（实测决策约 1000 ms → 中位 66 ms，旧版数据）。
- §2.2 Official Mark 保留原生精度 #607；约束乘子逐窗更新 #608（未逐条对照 K4/K9）。
- K6 队列续值 #610、#615：只在参考 touch 上成立，touch 变化即按撤单处理；未做到「真实回到无单状态」。#615 部署后遇限速即回滚，未观测。
- K0：恢复读不等 fsync、读响应组提交 #604；传输/时限失败的恢复周期重试不 Trip #606；Decision 后台写盘 #606/#612；轻量刷新与自有成交竞态改为重读 #613；控制快照续期不被模型更替打断 #617。
- K8：发送前绑定只含订单/持仓/模型身份 #613；与 K7「不发送过时经济结论」的关系未核对。

**实测到的阻塞（证据在 #485 当晚评论与 #mm-status）**

- CPU：事件线程与学习线程各需约一个核；事件线程约 60% 在 `joint::numeric::stability_certificate` 及相关矩阵收集/分配（10 s perf，02:28 UTC）。突发型 2 vCPU 额度耗尽后不可持续。
- 执行证据在 Watchdog 接管后为空（队列服务份额、拒单率、确认延迟），此后所有候选 Unknown。原因：交还后的账本没有学习检查点同切面的 Core 检查点，热恢复被拒，重建只看到分叉后的记录，空统计随后覆盖已安装执行律。修复见 [#625](https://github.com/highfreqymjz/binance-usdc-mm/pull/625)（#409 K8；带缺口续接、中断删失、执行律发布保护；[运行手册](OPERATIONS.md#学习统计的持久化)列出交还须保留的文件）；源码已过 `cargo check`，接管/交还同版现场 NotVerified。
- `/fapi/v1/exchangeInfo` 一步在事件线程 1.2–1.5 s，约每 13 分钟一次。
- 02:00–02:17 UTC 曾双边在簿并改价（当时为偏离 R3 的版本，不作为合格证据）。

**当时划分的写入范围**

| 任务 | K | 写入范围 |
|---|---|---|
| 事件线程 CPU 热点 | K0/#409 | `mm-core/src/joint/*` |
| exchangeInfo 移出事件线程 | K0/#409 | `auto_recovery.rs`、`service.rs` |
| 覆盖/空档归因/分段延迟记录 | #408 | `runlog.rs`、`daemon.rs`、`status.rs` |
| 条件冲击响应进入经济核 | M1/K1/#407 | `joint/hawkes.rs`、`online.rs`、`control/market.rs`、`mark_risk.rs` |
| K7 合规修复 | K7/#407 | `control/select.rs`、`model.rs`、`engine.rs` |

**#411 退役与一次性部署准备（[#643](https://github.com/highfreqymjz/binance-usdc-mm/pull/643)，base main 366b883a）**

- 已删：`docs/evidence/*.json`（无引用的旧拟合与已退役 Learner 证据）；`mm-report.py` 读取的 4 个已不存在的旧格成交字段。检查点/WAL 只接受当前 `STATE_VERSION`，无旧格式兼容解码。
- 待他人接管后删：`select.rs` `EconomicQualification::QuotePresence`（只为 12-03 当夜旧 WAL 保留；#639 的改动删除它，#639 尚未合并）。mandate 的 `minimum_window_fills` 已由 #410 删除；`evidence_window_seconds` 保留为所有者速率上限的度量窗口，乘子是该上限的约束价格（§8「有明确来源的约束价格」）。#411 不能因本 PR 关闭。
- 已删（公共学习固定窗口）：`public_learning.minimum_records/holdout_fraction/window_receipts` 及消费者 `cadence_due`（公共律发布、冷启动拟合、Official-Mark 重冻、触价律重估、控制求解依赖）、`learning_window::split_of`、`fitting` 的 holdout 评分（`ContinuousHoldout`、`batch::nll` 校准分支、`statistics` 的 holdout 诊断）、`mm-mkconfig.py` 三个字段。接管（§3、§16.2、#409 M0）：冷启动对实测内存界内保留的全部记录拟合（内存短缺时窗口不再增长、逐条逐出最旧，`window_evicted_records` 记覆盖），拟合识别出律即发布（§7：统计误差用于校准与排名，不是报价资格），之后先预测后观测与其 Poisson 约化做前瞻似然比模型比较，≤ −ln(1/α) 改发 Poisson 约化并重拟合，≥ +ln(1/α) 结束试验、释放窗口（§16.2：只决定模型更新，Ville 条件未证明，是模型比较启发式，不宣称 anytime-valid；Wald/χ² 与 score 复核同样不作检验水平）；已发布律在估计器信息度量下的 Wald 距离超过 `statistical_confidence` 的 χ² 分位才再发布；Official-Mark 律按前瞻稳健 score 检验、新识别坐标或无法预测的增量重冻；触价律按自发布后计数的前瞻 score 检验重估。`CANDIDATE_VERSION` 24、learner 合同 v7，新 WAL 部署。
- 已删（退出深度律逐深度成本表）：`ExitDepthLaw` 的 `cost: BTreeMap<d, Vec<m>>`（多深度出现时 Σd ≤ K(K+1)/2 格）。接管（#409 M0、K4/K6）：处置只读 E[Σ_{j≤m} dist; D ≥ m] 与 E[Σ_{j≤d} dist; D = d]，改存这两组按 m/d 的和（截断层下、层上、末格 D ≥ K 分开，增长时末格随截断质量移出），每侧 6 个 K+1 向量，一次入账 O(D)，退出价值与原表逐项相等（单测 `depth_costs_equal_the_per_depth_table_through_growth`）；K 仍由资本可达的 funded continuation 决定，不设数量门。K 增长前按旧 K 截计的剖面并入截断质量，不再当作 D 恰为旧 K。学习检查点 `trader-learning-v4`，处置律身份 v6。
- 部署入口：[新实例一次性部署清单](OPERATIONS.md#新实例一次性部署清单新实例新-wal)（新实例、空 WAL，按 §16.4 顺序，每步条款与通过条件）；新增 `deploy/bin/mm-mkpolicy.py`，沿用已审授权，只换部署身份与批准的开始时刻、T、T_g，已进发布白名单。构建只用默认 `live-orders`（`offline-tools` 已不存在）。本机 Zig 交叉构建 x86_64/glibc 2.39 通过（a5da6f69 时 release `6531ea4c…`，glibc 需求上限 2.35）。
- 部署前须核清旧实例 db2d8a9f 的真实订单、在途、仓位、费用和已消耗授权，保留 `wal-verify` 证据。该实例在 T 前停止、无关账切面，经营报告记 NotVerified。新目录与 WAL 不能重置已用额度。维护者负责确认延续现行责任的可验收配置或明确批准替代授权，并给出开始时刻、T、T_g。

负责人每轮只更新此页实际 owner、base→PR、消费者、证据、阻塞、下一操作；历史回执在 #485 和 Git 历史，不新增并行设计。此页不授予部署、发单或资本权限。

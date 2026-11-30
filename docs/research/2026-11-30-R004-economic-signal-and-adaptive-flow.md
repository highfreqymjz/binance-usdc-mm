# R-004 — 全系统自适应数据流与经济信号可识别性

冻结基线 19b8f63032838c79b4cd361dfa77491c4b41b7f5 (生产源码 #395 / 4aa6d7c7)。2026-11-30。非规范性研究记录，接续 R-001/002/003；关联 #96/#111/#110/#9。未改 Rust、设计合同、资金授权。状态：源码确认本地联合 Mark 标签的观测时钟退化，结构尾矩恒等式验证通过，实际经济优势 NotVerified。以下为生产主调用链研究，非逐行全仓安全审计。

## 恢复及决策问题
AGENTS.md、FINAL_SYSTEM_DESIGN §§3–9/11、IMPLEMENTATION_STATUS、PARAMETER_PROVENANCE、MATHEMATICAL_ACCEPTANCE 及 R-003 复核。#101 历史旧公开反事实研究：0 Maker fee 下六个 USDC 合约被动往返 front -0.35..-0.7 bp、back -0.7..-1.0 bp；24 次选品正下界且留出正结果为0，192 个撤单延迟/跟随变体为负。这是旧反事实，不是当前账户实盘结论，禁止再造回测。#372 已修首达识别概率，#376 首次成交和退出、#392 库存与预算预留、#395 I/O 问题均只来自提交说明。旧 BTCUSDC public Shadow 60s 474.55 ingress/s、0 完整经济决策、4698 Unknown、Trader/Learner 0.180/0.075 CPU 核、RSS 51900/43696 KiB；不作为当前 SOLUSDC 盈利/全链路性能证据。
H0: 当前公共/私有模型及联合矩能从合法真实订单数据独立识别与控制评价终点相符的成交条件净优势，并随新证据改善。H1: 现有本地成交 Mark 标签选择及未来状态压缩不能独立提供该优势，必须先建立直接因果标签与完整终点语义。不能把准确成交概率或通过资格当正 Edge。

## 生产数据流/自适应组件清单
1. connector -> Canonical Core/WAL -> 真实 L2、BBO、leader、aggTrade、Official Mark、私有执行、账户、Funding/规则。权威事实与预测分离。公共和控制 Learner 按各自已提交 WAL 书签/水位增量消费（public_learner.rs:866–961; learner.rs:4502–4558）；非全历史每步重放。I/O 实机仍待验。
2. 公共市场：control/market.rs:46–78 解析指数衰减和激发，q 为公开聚合总量，nq 不等于物理执行；93–132 截面盘口不平衡、参考不平衡/禁用参考、截距。public_learner.rs:1426–1450 现行 Hawkes 两个方向聚合成交通道（不是全 L3 多事件 Hawkes）；1463+ 初始真实窗口拟合，311–375/714–830 增量 trainer 收集 learning events/score，冻结 challenger、incumbent、去参考与 Poisson 对照前瞻评分。统计参数估计是存在的，非 RL 或离线策略训练。非所有计算常数都自适应（拟合预算、特征分层、时间段、容量、授权存在），未证明部署学习收敛。
3. public_learner/official_mark.rs:24–45 QR(Givens) 更新 5 特征、3 响应（间隔、signed ticks、ticks²）；321–350 独立前瞻资格及当前条件检查。Mark 风险不是成交后条件 Alpha；控制中其他 Official Mark/命令路径及风险边界保留。公开市场记忆和参数适配不是直接学习利润。
4. execution.rs:90–153 权威订单/代际更新，ahead=[0,covered displayed depth]，不是完整 Bayesian L3 后验；非公开优先权保持区间。learner.rs:898–935 service_fraction=[0,1] 始终结构支持，并非已学习精确服务比例；实际自适应在 fill_learning.rs:1100–1180/1534–1617/1707–1757 中按真实曝光、样本和共享 log hazard 修正、局部概率/Mark 区间、冻结训练及评分、到期/失效撤销。命令结果分层评分、触价强度、真实延迟、部分成交、现金等另由 learner.rs 收集。model.rs:675–699 优先精确 local cell，再有联合特征支持的 shared cell；has_live_fill_evidence 只是存在某格，不是全域。
5. kernel.rs:1491–1719 当前公共首次到达核是双向聚合通知、触价变化、Horizon；Mark 变化默认完整支持，非明确 Mark first-arrival row；原始公共路径近似与真实所有事实复核不是同一过程，R-003 的 residual 仍须保留。fill.rs:203–282 结构危险尾校准、物理量上限、价格匹配 Frechet、经验尾部、概率质量相容；278–318 projected fill moments；kernel.rs:1410–1464 shared prefix 使用 tail*Mark 支持外包，非已识别协方差；604–640 利润使用该联合矩及真实费率。保留安全包络、量守恒。不能把 E[F]E[Z] 当联合矩。
6. learner.rs:4480–4526 真实 markout、attempt、fill、exit、order、funding 独立统计；5270–5320 执行模型改变时构造新 Model，单水位变化不换身份；5330–5352 组装终端、Funding、Mark风险、order continuation；5465–5508 生产 LocalReview/flat snapshot；R-001/R-003 限制。库存格依余额/保证金/实际规则、订单义务；InventoryPolicy 半群 + 参考策略改进，终端费用/退出、资金费。reward.rs:406–436 profit unit weight 减风险、请求、资本占用影子成本；learner.rs:2228–2268/4540–4547 实际窗口约束违约经指数二阶矩归一化、授权步长/上限投影更新乘子，不是硬风险代替。Trader live_action_advantage 与发布固定目标复核，发送保护及权威账本独立。此处继续依 R-003，不再提出改架构。
7. mm-core/learning.rs:11–13 已有 Official Mark 1/10/60/300s，BBO 10/50/100/500/1000ms markout 及退出诊断；learner.rs:689–741/865–894/5736–5742 统计真实 fee-adjusted markout，延迟 fee 更新。检查本文件中消费者为诊断汇总和 status；ExecutionLaw 构造(898–935) 不消费这些统计，不能宣称这些固定 horizon markout 已作为条件经济动作估计；其他 command/clearance/terminal 价值证据仍可能反映后续收益，不能说整个系统所有未来价格信号为零。

## 核心发现：本地成交标签的时钟语义
fill_learning.rs:607–615/655–672 保存 origin Official Mark ticks=floor(price_atoms/tick) 及 origin 时钟。470–581 watching：intervening_cut=reference_inputs_except_trade_changed(...) 或 execution.orders 不同；508–520 对 intervening_cut/触价/代际/复核终点终止 exposure，先于 522–570 公共成交创建 label；549–555 仅使用已收到且足够新鲜的 Official Mark 与 origin Mark 的差。learner.rs:4155–4179 market_inputs_except_trade_changed 明确比较 Official Mark (price_atoms,receive_ns)。497–507 early private fill 特例仅允许 isolated_private_trade（717–748 仅真实 Fill/可选 FILLED terminal，非 Mark 更新）。因此在每个相关事实均被观察、origin 未被替换且沿正常 watching 路径时，非零 Mark 更新一定先结束 exposure；通过此路径获得的非缺失 Mark 标签只能为0。后续 awaiting/settle 不更新 mark_move_ticks（786–900），不能观察实际 fill 之后的 Markout。此结论仅针对本地首达成交标签，不适用于 command cash、退出、其他风险或固定 horizon diagnostics。若 estimand 严格定义为首个观测事件之前最后 Mark，零是合理的；不得将它解释为成交后逆向选择或完整库存持有期回报。现有原始核未把 Mark/所有中断当成明确竞争事件，必须检查 conditioning 一致性。现有 interval 仍可能宽，不声称生产已经错误盈利。
- settle:799–801 聚合 native IDs 必须 singleton；866–868 要求私有 fill.quantity==整个 public print；其他量不确证保留 None（censored），不是假零。匹配价位、真实 own native ID 与执行时钟必须保留。多 native trade 聚合中如只成交其中若干，严格唯一 ID/区间关联可以给部分识别的量区间，但不能仅凭范围猜测撮合。即使该样本无法用于本地首达服务统计，已验证私有成交仍可用于独立的实际 action/markout 经济诊断。306–322 end_exposure 只写诊断而非 retain 校准；需分别记录 competing stop 和 unknown，不能把被策略选择的幸存样本当全样本。
- 1619–1643 本地校准对宽 quantity band 已正确放弃条件平均 Mark 乘中点，使用全 Mark support；score 1206–1265 用点近似及 exact/mature 子集，joint squared error <= zero baseline 可通过零标签，不等于正收益。现有 uncertainty 保守；主要缺陷是目标可识别性而非公式错。
- select.rs:416–452 Identification 清空 fill_cells, 固定 service_fraction 两端，Pinsker 下界排序。对真实私有 log hazard 与经济净收益不确定性的闭环并不直接收缩；但端点探针已批准，不能只因这一点替换，后续以实际信息/成本判断。

## 数学与独立最小实验（已用 container Python 执行）
令 F>=0 为成交 lot，d=±1, Z=ΔM ticks, m=每 lot-tick 金额, p/M0 同 tick 单位, maker fee rate φ。即时自融资分量 EΠ=m[q E Z+d(M0-p)E F+d E(FZ)-pφ E F]（再加完整 Funding/其他现金，扣真实费用舍入；库存续值另计）。候选相对 Keep/Wait 用共同终点及真实联合后继。尾部恒等式 EF=sum P(F>=k), EF²=sum(2k-1)P(F>=k), EFZ=sum E[Z 1(F>=k)]。实际枚举 Q=1..8, F=0..Q,Z=-5..5 的484条原子结果，三式全相等；保留已有前缀机制。
反例 A: 等概率 (F,Z)=(0,-2),(2,+2) vs (0,+2),(2,-2)。两边 EF=1,EZ=0,EF²=2,P(F>0)=.5，EFZ=+2/-2。bid 价差收益 3 tick/lot、费1.44 tick/lot（假设 SOL72, tick .01, fee2bp），即时净优势 ticks*lot 为+3.56/-0.44，乘 m=0.0001 USDC 得 +0.000356/-0.000044 USDC；无库存、其他成本和续值的构造反例，非实际盈利。只改变依赖结构就可翻转净优势。
反例 B: band[4,7] 等概率 F=4或7、Z=±4，EF=5.5,EZ=0，但 EFZ=+6/-6；已有代码宽band退回支持正确。建议仅在有同一 action/endpoint/quantity support 证据时保存直接 joint moment 或 tail joint moment，不再用条件均值*随机数量估计。直接样本 Y=FZ，可增量存 sum lower/upper、n、必要二阶矩；全量 Q 逐手更新非必要，单次标签可用尾部 range-update 或已有 band 统计；仅在真实可迁移条件内共享。
反例 C: 若成熟标签比例1-c，平均净边际+0.2 ticks*lot，缺失真实收益只知[-10,10]，完整均值的部分识别区间 [(1-c)*.2-10c,(1-c)*.2+10c]。c=1/2/5/10/20% 得下界 .098/-.004/-.31/-.82/-1.84、上界 .298/.396/.69/1.18/2.16。阈值 c<.2/10.2≈1.96% 才在该假设下保证正号，不是生产阈值或实测删失率。必须先区分 competing events、真正缺失及实际选择；只对同一目标总体做此界。
固定单次一侧 Hoeffding (alpha=.025, bounded width w, mean gap=.2), n>=w² log(1/alpha)/(2*.2²)。w=2/10/50/200 得185/4612/115278/1844440。不是实际样本要求；现有多重/时间一致预算更严格，相关/非平稳条件需验证。显示为何收紧有效支持和直接统计比盲目增加模型复杂度重要。可研究 Howard et al. empirical-Bernstein confidence sequences；必须前瞻、保守区间和真正可积/有界假设，不擅自降低置信度。
经济底线：假设72 USDC, tick .01, 两侧 Maker 2bp，平仓往返仅手续费需约4bp=0.0288 USDC/SOL=2.88 ticks，实际整数价差及两侧价格费用变化另算；不是说每单一定亏损，库存方向收益/价格改善/合法实际返佣可改变结果。不得用未来未知返佣或成交量补贴负 Edge。

## 文献
Wu et al., Queue-reactive Hawkes models for the order flow, https://arxiv.org/abs/1901.08938 (公共 order-flow 预测，与收益独立)；Albers et al., arXiv:2502.18625, https://arxiv.org/abs/2502.18625 (Binance BTC 永续 live experiment, 成交率与后续回报负相关，非本 SOLUSDC 实测)；Lehalle & Mounjid, Limit Order Strategic Placement with Adverse Selection Risk and the Role of Latency, https://arxiv.org/abs/1610.00261 (失衡、延迟、逆向选择)；Howard et al., Time-uniform, nonparametric, nonasymptotic confidence sequences, https://arxiv.org/abs/1810.08240 (随时有效覆盖与方差适应，明确条件)。研究未读取完整论文 PDF；核对公开摘要及可访问文献记录。既有 #101 结果不重复实验。

## 决策及后续实现合同
保留公共 QR-Hawkes、结构 FIFO、共享矩、库存半群及现有风险。否决无条件 Markout 加入当前奖励（double count）、单纯提升成交率、加新预测器或重新拟合策略作为解决。当前直接批准只读对齐诊断，不批准未经证明的跨 horizon 新收益项或扩大授权。
1. 明确每个模型估计对象与消费者：public first-arrival, observed Mark at stopping cut, post-fill fixed diagnostic horizon, full clearance/continuation endpoint；对每种 label 记录 origin, public/private execution identity, actual timestamps, horizon, mark source, missing reason, order generation, model/authorization and WAL cut。列出 local fill labels nonzero/zero/missing Mark、singleton/multi-native/partial fill、interrupted competing event 计数、直接 moment 宽度与命令/退出/Mark risk 资格。只用现有统计/诊断与最小聚合，不新建 recorder 或 full raw archive。
2. 真实因果验证：在相同已选择动作及合法原证据中，用现有 markout schedule/真实 ledger 连接私有成交与未来同口径价格/可执行退出，保持 decision time vs fill time 区分，按预先确定窗口、方向、几何、已有特征、模型身份，报告零成交、删失、非重叠有效样本和真实 fee-adjusted outcome。对照 public likelihood、fill calibration、joint moment、净财富，不宣称固定 horizon 代理等于完整策略价值；无选择概率/重叠覆盖不能作未选择动作反事实。不要求新发单或放宽现有资格。
3. 若证实 local Mark clock 退化，保留首达正确估计，另使真实联合停止核/续值覆盖后续价格变化：优先复用已有 command/clearance/terminal 和 markout evidence，明确共同终点与有符号财富分解，不能将不同期限的同一收益重复加总。只在同一目标、可达状态、条件支持成立时增加直接 joint moment sum 或 tail joint sum；删失使用有证据区间，缺失保持 Unknown。可证明 singleton 多 native 局部标签扩展时才启用，不造虚拟成交。没有完整 horizon/continuation 证明前只做诊断。
4. 决策指标：同一真实前瞻窗口中的净交易财富及可执行退出后收益区间、实际费用/Funding/成本、净收益每成交名义额和每时间；与现有零联合项、纯结构服务预测及原策略实际预测作同样标签的前瞻对照（不是假设其未执行动作的利润）。只在可信经济增益及资源成本有证据时修改模型，未识别时维持 Unknown/独立保护，不扩大资金。
5. 最小现场证据：冻结当前 Tokyo SHA、WAL cut；输出 fill exposure reason/Mark label availability and nonzero, aggregate native count/own fraction, train/score counts and intervals, per side actual markout at supported horizons, exact net fees, own fill/exit episodes and continuation gate, model parameter revisions/coverage; 不导出密钥或完整行情。不需要人为制造仓位。若无法取证保留 NotVerified。

已证明：首达本地 Mark 标签在上述正常时钟合同下退化为零，联合矩不可由边际确定，484条尾矩恒等式，删失部分识别与样本宽度示例。
已证伪：仅凭更好公共 likelihood/成交率即可保证净优势；条件宽band均值*数量可代替联合矩；首达零 Mark 标签可代表未来成交后收益。
未解决：真实联合停止核的条件充分性、后续库存状态压缩误差（R-003）、当前真实标签分布、实际净 Edge、实际运行成本/延迟与候选相对收益；固定 horizon 指标不可自动用于策略价值。R-001/002/003 不因本研究关闭。

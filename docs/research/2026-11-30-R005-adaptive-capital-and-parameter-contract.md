# R-005 — 自适应资本目标、经济信息与参数来源收敛

2026-11-30；研究基线 fcc372f1d92115765581f82a480aba53743734dc。非规范性研究；维护者明确不希望固定最大亏损作为交易控制输入。该意向不是修改真实账户权限、历史授权或启动实盘的许可。R-001–004 仍有现场/数学未完成项。当前只登记候选设计及已证数学，不更换生产目标。

## 源码事实
- risk.rs:52–119 仍要求 loss_reference_equity_product_atoms、protected_product_atoms、maximum_loss_product_atoms、experiment_loss_product_atoms；capital_authorization 可按账户权益，省略 gross cap 走 AccountResources；显式 null 禁止增险。账户/权限、到期、退出策略保留。
- engine.rs:2837–2962 与 safety.rs:290–326 使用固定亏损、历史消耗、预留与授权压力幅度/增量损失；engine.rs:3733–3742 未配置 stress 拒绝普通增险，配置 maximum_loss_touch_probability 则因无动作证书拒绝。新版已按共同上下 Mark 端点求压力损失，不是旧版每单独立最坏方向简单相加。不得宣称旧问题仍未修。
- reward.rs:411–437 profit 单位权重减 running_risk、requests、capital_seconds；learner.rs:2280–2355 按固定证据窗口、最少 fill、授权步长/上限/噪声尺度更新三乘子。risk.rs:118–199 仍需人工经营率及 multiplier 配置。maximum_missed_windows 已移除。旧文档仍不完全一致。
- mm-mkconfig.py:399–542 live policy 要求 exit_reserve ratio、capabilities、account policy、mandate、精度/inception 等；识别要求 review_ns、maximum_solver_time_ns、maximum_solver_work、minimum_fills、evidence_window_ns、minimum_effect_samples。真实规则/佣金/保证金从交易所读取。308–337 固定5档、16384/8192/4096、25%留出、99%置信、3000ms默认年龄、2..256 dyadic mark bins；478–513 默认容量与保护时间。
- fill.rs:19–107 当前是 micros 连续特征及 signed dyadic signature，不再是旧 ±.25 阈值，修正过时 PARAMETER_PROVENANCE 描述；数量 dyadic bands 是可扩展数值结构，不是固定最大订单。kernel.rs:75–76 固定到达证据键1/5/20/100/500/2000ms。learner.rs:983 service_fraction=[0,1] 是物理支持，不能凭点估计缩窄。public_learner.rs:1444–1448 cap_multiple=10, 400 iterations, initial_step=.5, parameter/objective tolerances。R-004 本地 Mark 时钟问题仍须核对真实经济反馈。
- 现有库存半群是 additive value vector；不能将对数效用直接加到旧 profit/risk scoring 然后称等价。真实资本非零、动态财富、未来退出债务必须显式建模。

## 数学目标及限制
市场概率不能识别用户的风险偏好。若维护者选择专用账户全部授权可承担损失，不再设置固定 USDC 止损，建议研究 robust finite-horizon expected log of positive net economic capital，外部转账切分经营收益、真实负债/清算费用计入；不假设逐仓保证亏损不超过存款。终点保留实际授权/处置期限，保护不受经济模型阻塞。W 为净风险资本，非杠杆名义额或 cash balance。V(t,W,s)=sup admissible policy inf plausible law E log(W_T/W_ref)；若要求递归稳健性需明确时序一致/rectangular ambiguity 或承诺策略，非随意逐步选最坏分布。W_T<=0 不允许定义 log，破产可能性使期望 log 为 -infinity，故无可靠尾部支持时可能正确不交易。不能删除硬权限、真实交易所 margin/liquidation、未决义务、费用/退出准备、真实账户核账，不能承诺零破产/固定最大损失。若无法接受损失整个授权资本或可能超额负债，不适用无固定止损的授权模式。
现有联合核路径收益 Delta W=q_old Delta M+ signed F*(M_end-P_exec)-fees+funding+other cash。全部按共同终点，与 terminal/continuation 不重复；E[F], E[F²], E[F Delta M] 不足以确定 E[(Delta W)²] 或 log，缺 F²Z² 等联合项，必须用真实 joint support 或有证上下界。可直接在已有概率质量/后继区间上评估 log，或使用以下低成本保守界。
设 X=Delta W/W, X>=-a, 0<a<1。c(a)=(-log(1-a)-a)/a²。由 log(1+x)=x-x² integral_0^1 t/(1+tx)dt，积分随 x 单调下降，故 log(1+X)>=X-c(a)X²。取期望、合法下界 mu_L 和上界 m2_U 得 mu_L-c(a)m2_U。a 来源于真实路径最大相对损失的有效包络，不是新增配置；若无 a<1 则不能使用该界。a→0 时 c→1/2。用于单个已匹配终点的局部增量或完整终端财富近似，不能代替整个 mandate 值；若逐步累加 log 增量需同一资本过程与一致未来续值。现有库存格只包含 q，财富与路径状态压缩误差需研究证明；不引入全高维 QVI。若保持 profit 单位，一阶二阶近似的货币目标 E Delta W - E(Delta W²)/(2W) (仅小风险近似)，局部风险价格与 1/W 有关，现有 running_risk 是持仓价格变动代理，不等于完整财富二阶矩。不能简单设 running_risk=1/(2W) 并宣称精确 Kelly。
实际 Python 实验：对称分布 X=-.17,.23 各半；稀有损失分布 X=-.99 概率 .0370233246946，X=.0692156862745 概率 .962976675305。两者 E X=.03,E X²=.0409，E log(1+X) 分别 .0103422955964 与 -.106051134790。证实同一前两矩可翻转资本增长符号。对 a=.01,.05,.2,.5,.9,.99，c=.503358535,.517317755,.578588783,.772588722,1.731586535,3.688572784；每组10001个 x∈[-a,5] 浮点核对通过（非形式证明替代）。对称二元收益 ±f，p胜，最优 f=max(0,2p-1)，p=.49,.505,.51,.53,.55 => 0,.01,.02,.06,.10；这只是解析例，不是 SOL sizing 或市场拟合。

## 参数收敛（按依赖，不创造新硬编码）
1. 资本/保证金：用实际权益、可用保证金、交易所规则、订单竞态及退出义务构造唯一可行域；固定量 cap 仅额外明确授权。风险随资本/联合分布而变；旧历史亏损/识别消耗保持审计，不借新模式回补旧授权。固定 maximum_loss、experiment_loss、stress 需要在新授权模式正式批准、经济/尾部/保护验收后退役；不改成 u64::MAX，不把全部资金视作保证可用，不能删除独立保护。
2. 资源：request hard capacity 按真实窗/保护预留；capital 按实际 margin，若无额外运营约束，不再另设同义 rate/乘子。稀缺资源的价格来自同一参考价值在可用资源改变后的差分，如 V(s,r)-V(s,r-1)；不是自动得到常数。若需保留长期平均约束，必须明确其经济含义，使用实际对偶目标和线搜索/自归一化方法；AdaGrad/coin betting 不保证本项目的受约束非平稳控制稳定，也不能自动产生授权限制。先比较消除冗余约束与保留对偶的成本。
3. 识别：经济价值而非成交 JS。对可信预测 law/后验定义 EVSI=E_y max_a V(a|y)-max_a V(a)，同一未来机会/时间尺度。实验成本、即时财富变化和后续风险通过同一 value 比较，不重复扣；没有可识别后验/保守信息下界时不能声称探针必值钱。若无法取得经济证据，则可能安全等待/明确授权实验，不能保证零成本冷启动。固定识别预算的退役须以新资本授权和可证探针净价值/风险承担为条件；保留真实最小合法量、未决预留与完整 R-002 归属。
4. 时间：保留真实事件、到期、Funding、风险、命令有效期。复核/撤改由现有 stopped kernel 在共同终点下比较，下一触发为事实更新/实际截止/首次可证优势失效；计算资源及网络耗时要留余量。旧 review_ns/seconds 与统计 arrival band 身份分开；不能截短后沿用旧标签。R-003 跨切面证明未完成。任意固定TTL不用作策略输出。
5. 统计：用预先声明覆盖预算的 confidence sequences/有效预测区间，在实际动作经济差的误差要求满足时成熟。时间一致性不自动给非平稳下一事件条件覆盖；监测预先定义的预测残差、分段可比、漂移和删失。保留 frozen challenger，避免重复择窗偏差。无有效证据则 Unknown；不可随盈利结果调置信度。学习窗口根据证据稳定性、预测价值、内存而非固定样本数，但最小数学秩/可识别性仍保留。R-001/R-004 不关闭。
6. 公共特征/分层：保留 dyadic 结构及共享 prefix，先用真实前瞻评分验证5档与候选深度/距离；基于观测支撑、队列物理量和动作误差收益决定合并/细化，只有子格有真实标签或共同充分统计才复用，重新绑定 schema，禁止伪造历史子格。解析公共首达积分按核误差细化数值求积，不能混同 execution 标签固定 strata。service_fraction 仍是物理区间，校准可收紧预测而非捏造物理真值。
7. 拟合/求解：现有 400/.5/1e-6/1e-9/10 的来源审查；使用目标/梯度可行下降、尺度归一化、资源停止及 held-out 真预测；非凸仅能保证局部/驻点条件，不因迭代停止宣布真参数。求解工作按可用时间/内存与优势区间宽度逐步收紧；预算不足保留有效界/Unknown。只有严格 dominance 时停止候选比较；不能把误差容差设零导致无限算。网络/CPU测量用于预算，硬协议时限和主机容量仍在。
8. 工程：保留最大帧、WAL分段、主机安全上界、请求窗口和 lease/countdown；由实际协议、cgroup/磁盘及延迟取证配置，不能完全依赖平均/分位延迟作硬安全保证；无穷状态不允许。删除历史容量瓶颈、重复校验及过时配置后验收恢复。真实手续费精度、tick/lot、账户模式来自权威事实。无任意 per-symbol 人工 alpha。
9. 最小部署目标为 symbol、账户/凭证、资本范围及风险目标（如全部专用资本承受、log-growth）、交易权限/杠杆/期限/退出；显式选择而非市场自动推断。统计覆盖和工程约束可版本化策略，不要求每个交易对手填。旧 schema 交接未验收。

## 文献及边界
Busseti/Ryu/Boyd (2016) Risk-Constrained Kelly Gambling https://web.stanford.edu/~boyd/papers/kelly.html：growth 与 drawdown 不同，若要求回撤概率仍需独立偏好。
Howard et al. (2021) https://arxiv.org/abs/1810.08240 ：时间一致区间，非平稳条件迁移须另证。
Bifet/Gavaldà (2007) https://doi.org/10.1137/1.9781611972771.42 ：自适应窗口，适用假设不能照搬。
Duchi/Hazan/Singer (2011) https://jmlr.org/papers/v12/duchi11a.html ; Orabona/Pal (2016) https://proceedings.neurips.cc/paper/2016/hash/320722549d1751cf3f247855f937b982-Abstract.html ：自归一化/parameter-free OCO，不等于无风险偏好。
Chaloner/Verdinelli (1995) https://doi.org/10.1214/ss/1177009939 ：决策效用实验设计。
Wu et al. https://arxiv.org/abs/1901.08938 ：QR-Hawkes 预测，保留已有公共核。
本轮阅读公开摘要/文献记录，未逐篇核对完整论文。

## 决策与最小后续证据
已证明固定金额不是唯一风险控制选择，市场参数不能决定风险目标；前两矩不足反例、log 保守界。已证伪仅将风险乘子除余额就能精确实现资本增长。未解决实际联合财富尾部、非零库存退出、跨切面续值、真实经济优势、识别 EVSI、长期资源价格、迁移与生产速度。
先取得真实共同终点的联合财富增量/退出负债、每动作可达支撑、风险资本、实际 request/margin 及预测/校准区间；用现有核对照现有 additive 评分与 log 下界，记录覆盖、可计算候选、符号差、耗时。先做独立最小确定性数学核对和只读真实统计，不新增交易、不改变授权。若 log 证据和财富压缩不支持，保持 NotVerified，不强制重写或默认无止损上线。只有证明新目标可执行且维护者批准风险政策后替换旧字段/分支，同步生产合同。禁止添加第二控制器或全高维 QVI、RL、大型回测、Shadow。
# Binance USDC 永续高频做市：联合自适应系统规范 v2.0

2026-11-08 实施合同补充：稀疏 CTMC 的概率截断界和奖励截断界分别输出，奖励界以奖励单位计量；两者均不包含模型误差或未知支持域误差。协作及阶段验收流程见 COLLABORATION.md。目标架构仍以本文全部条款为准，离线检查点不代表全部模型已完成。

设计日期：2026-11-07，America/New_York。适用规模：个人约 1,000–5,000 USDC。状态：唯一目标架构与实现规范；尚未完成 Binance 实现、校准或盈利验收。

2026-11-07 实施修订：用户要求删除旧 Kraken 代码，覆盖本文此前的原地保留安排。旧组件仅在项目外留档，活动 workspace 只含 Binance 两个 crate；下文历史对照不表示旧代码仍在项目内。

本文替代此前固定金额网格版 FINAL_SYSTEM_DESIGN，以及外部 V1 中与本文冲突的结论。活动项目已迁移为 binance-usdc-mm；旧 Kraken 代码已移出，Binance 实现正在进行。实施进度仅见 IMPLEMENTATION_STATUS，历史结果仅见 VALIDATION_LOG。

2026-11-08 实施合同补充：稀疏 CTMC 的概率截断界和奖励截断界分别输出，奖励界以奖励单位计量；两者均不包含模型误差或未知支持域误差。协作及阶段验收流程见 COLLABORATION.md。目标架构仍以本文全部条款为准，离线检查点不代表全部模型已完成。

2026-11-08 工程底座修订：按 [FOUNDATION_REVIEW_AND_PLAN.md](FOUNDATION_REVIEW_AND_PLAN.md) 冻结事实/推断接口和安全优先实施顺序；规则和协议版本保持更新，已有概率模型保留为离线消费者。修订文档明确当前已实现项与生产验收阻塞，不能将设计冻结视为系统完成。

## 0. 本轮审查结论与逐章处置

外部 V1 的正确方向是：合法 tick/lot 上求解、单写者事实内核、账户级联合动作、承认 L2 队列不可直接观测、未知订单必须对账。本规范采纳这些方向，但不接受仅凭小资金就撤掉 Hawkes、隐状态推断和继续价值，也不把抽象 argmax 当成已经实现的优化器。

| 外部 V1 章节 | 审查结论 | 本规范补充或修正 |
|---|---|---|
| 0 架构决议 | 大体采纳 | Hawkes 为核心；逐仓资金分配明确建模；隐状态不等于人工行情倍率 |
| 1 模型变量 | 采纳并扩展 | 区分事实、未决可达集合、市场隐藏状态、参数后验、风险剩余额度 |
| 2 盈利价值 | 需要修正 | 统一自融资财富、增量继续价值与最终退出；避免重复扣费用和终值 |
| 3 数据 | 采纳并补全 | 观测过滤、批次聚合、RPI、参考价格、合约变更、接口版本和补数合同 |
| 4 事件核 | 改写 | Queue-Reactive Marked Hawkes；观测似然与潜在事件桥接；不把聚合打印当原始订单 |
| 5 Queue/Fill | 保留并补全 | 联合队列、CTMC 适用条件、近似误差、策略导致的删失 |
| 6 动态尺寸 | 保留并落实算法 | 首次/全部成交区别；无凹性假设；增量组合搜索；无法证明的上界不得剪枝 |
| 7 订单管理 | 采纳并补全 | 原生改单纳入目标动作；停止时刻不等于撤销完成；中间执行状态也须可行 |
| 8 幽灵订单 | 采纳并强化 | 双轴状态机、数量事实先于费用完整性、恢复闭环、UNKNOWN 不自动超时清除 |
| 9 风险 | 改写边界 | 硬不变量、模型风险约束、资金偏好分开；有限情景不是全世界损失保证 |
| 10 费用 | 采纳原则 | 不确认当前 0 Maker/4 bps Taker；统一单边与往返成交分母 |
| 11 Rust | 采纳并对齐源码 | 有界异步计算、落盘 ACK、版本化提交；无须新造分布式平台 |
| 12 上线顺序 | 采纳 | 无固定资金档位；试验规模也受独立试验损失预算与信息价值约束 |
| 13 模型删减 | 部分否决 | 保留 Hawkes、变点过滤、续值；移除不适用的公开 L3 个体身份和跨资产库存图 |
| 14 事件循环 | 采纳并修正 | 不等待完整账单才更新成交敞口；不让慢求解阻塞安全；支持参数热切换回放 |
| 15 资料 | 更新 | 使用 USDⓈ-M 对应文档，标记文档审查、实现测试、账户实测三个不同完成度 |

附带《最终架构决议》的十部分与上述内容对应；其中“六个模型足够”“不再增加模型”“删除 Regime/IMM/Softmax”均属于待审查的作者意见，不作为用户授权。本文按可识别性、校准结果、经济贡献和运行成本决定模型职责。

撤回我上一版的：125/250/500 等金额档位、固定两层、固定 30 秒清仓、固定 3 倍杠杆、固定资本使用比例、固定 18 个队列假设、固定 Hawkes 三个记忆尺度和 0.85 分枝上限、经验近邻情景替代完整预测内核、全面禁止原生改单。这些数值没有来自该账户和市场的验证。

## 1. 最终边界与架构决策

1. Binance Global USDⓈ-M 中经账户确认可交易、USDC 结算的加密资产线性永续；第一版同时只交易一个合约。产品资格以真实账户和当地适用规则为准，不从用户的时区推断居住地。
2. 专用账户或子账户，One-way、Single-Asset、Isolated。关闭自动追加保证金；不让其他程序共享订单和抵押品。隔离不保证无损，也不能把账户全部 USDC 都误认为已划入该仓位。
3. 一个联合信念模型、一个账户级优化器、一个独立安全与执行内核。所有统计模块提供分布或状态，不独立输出报价倍率。
4. 以 LIMIT+GTX 提供普通 Maker 报价；保留 Keep、Post、Cancel、Amend、顺序 Replace、受限重叠 Replace、Wait、reduceOnly IOC/MARKET。每种路径分别建模和验收。
5. 订单数、价格、数量、双边分配、持有时间和经济重算时间由当前价值与约束决定。数据更新频率、模型重算频率、实际请求频率是三个不同量。
6. Rust 单写者反应器，专用有界计算任务、日志任务、冷 REST 任务和看门狗。沿用现有 mio/rustls/tungstenite 基础；热路径不用 CCXT、Python、数据库或远程模型服务。
7. 不做跨所对冲、机构资产转换图、多人交易博弈或动作神经网络。保留小参与者近似的适用域检测，以及真实主动退出的盘口冲击。
8. 不承诺每个时刻都挂双边、不以刷量或手续费返还为独立目标。资金有正边际净价值且风险允许时应扩大；否则可以少挂或不挂。

部署选择单台受支持的 Linux 主机和同一地区的低延迟网络。主机地区、CPU/内存规格由公开流接收与获准测试的端到端测量选定，不宣称某个云区域天然最近。禁止双机同时持有交易写权限；恢复期间只有一个经过 fencing 的执行者。

## 2. “不硬编码”的准确实施规则

| 类别 | 来源 | 能否由行情自动改变 |
|---|---|---|
| 交易所事实 | filters、费率、限频、保证金档位、账户模式、产品状态 | 发现变更后更新版本，重新审核动作 |
| 资金委托 RiskMandate | 可投入资本、保护资金、最大可接受损失、尾部容忍、试验损失预算、必要时结束时间 | 模型只能使用剩余额度，不能自行放宽 |
| 统计参数 | 强度、标记、记忆尺度、变点率、队列分布、延迟、价格转移、尾部误差 | 根据观测推断，带版本与不确定性 |
| 计算资源 | 内存容量、截止时间、数值容差、日志空间、设备故障处理 | 来自压测/精度要求，可调度但有物理上限 |
| 交易动作 | 价格、合法数量、层数、撤改单、减仓、下一次复核时刻 | 由组合控制器求解 |

禁止在交易配置中放 sizes=[...]、fixed_spread_bps、quote_fraction、regime_multiplier、forced_inventory_age。允许配置交易所能力、风险委托、统计先验和数值误差预算；每个数值必须记录来源、量纲、版本、作用范围及失效行为。

“可亏多少钱”不是从 1,000 美元唯一推导出的市场参数。本文确定风险委托的字段和执行机制，不把任意 2%/5% 包装成模型答案。尚未提供的个人风险授权保持未配置；这不妨碍开发、研究和验证，但不得拿助手曾经给出的比例作为实盘授权。

统计先验和结构也不是“零假设”。它们必须公开、做敏感性检验，不能只把人工系数改名为 learned。工程容量若经常约束动作，必须在机会成本报告中暴露，而不能藏成“最优结果”。

## 3. 合约选择、参考流和账户资本

### 3.1 单合约选择

先按 exchangeInfo 与账户能力筛出 USDC 线性加密永续；排除未实现的 TradFi 会话产品、交割产品和不兼容抵押模式。ETHUSDC、BTCUSDC 等仅为待测候选，不能凭名称固定赢家。

在相同资本、风险委托、实测延迟和费用下，对候选合约分别计算时间外的净收益率（USDC/小时）、执行容量、尾损、最小数量粒度和模型支持域。以满足约束的预期净财富增量选一个；计算运营费用和切换成本。只有净值证据有区分度才更换；更换前清理仓位、订单和 UNKNOWN，重新 bootstrap。没有被验证的赢家就记录证据不足，不编造当前最优币种。

### 3.2 参考价格

对当前基础资产，采集对应流动性较高的 USDT 永续 bookTicker/aggTrade，以及 USDCUSDT 现货价格。若对应市场不存在或无增量预测价值，模型显式退化为本合约信息。

令 S 为 USDT/USDC 的报价（USDCUSDT 每 USDC 值多少 USDT），参考本币价格为 P_ref_USDC=P_base_USDT/S；同时估计基差及时间对齐误差。不用两个不同时间的 mid 直接制造套利信号。参考价格是条件变量，不等于本账户可成交价格，也不假设 USDT 和 USDC 都永远等于 1 美元。

### 3.3 逐仓与杠杆

账户权益 E、逐仓保证金 M_iso、可用钱包余额 B_free、剩余风险预算 R 分别保存。额外保证金投入和撤回属于有 ACK、可能 UNKNOWN 的资金命令；未确认不能供报价占用。

慢控制联合选择合法杠杆档位 ℓ 和逐仓分配 M_iso，快控制在已确认配置内优化订单。最小合法杠杆只是在同等经济机会、同等可用风险条件下的偏好，不能先算一个不依赖杠杆的最大仓位、再任意套 ℓ。应比较各可行 (ℓ,M_iso,订单组合) 的同一目标，包含资金调拨时延与变更限制。

不会每秒修改杠杆。只在无未决命令、模式切换安全条件满足且配置改善可被验证时执行慢层变更。拒绝或未知时沿用已确认配置，不能透支未来可能分配的保证金。

## 4. 统一状态、时钟与信息集

事实状态 F_t：

    validated L2 + coverage + sequence epoch
    own orders + cumulative fills + trade IDs
    confirmed positions + wallet/isolated ledger + fee/funding evidence
    pending command reachability sets + rule/account versions
    connection health + actual request counters + durable journal cursor

概率状态 b_t：

    P(queue ahead/behind, latent event histories, market change state,
      Hawkes memory, execution/delivery latency, model parameters
      | all observations locally available by time t)

控制状态 S_t=(F_t,b_t,remaining RiskMandate,resource budgets,session context)。

每条输入保存交易所事件时间 E、交易时间 T（若提供）、本地 wall time、monotonic receive time、connection epoch、本地序号、源消息 ID。回放与交易只用“当时本机已可获得”的信息；晚到消息不能修改过去决策。跨流不以 T 或 E 构造不存在的全局撮合序。

用 /time 与往返时间区间估计时钟偏移和不确定性；monotonic 计超时，wall clock 只做签名和日历。网络 RTT 不是撮合生效时延，交易所 T 也不是无误差的本地到达时刻。

事实层不接受“模型认为已经成交/撤销”。但私有流已经确认成交数量而费用未齐时，立即更新敞口，费用进入待补账字段；不能等 ACCOUNT_UPDATE 后才承认风险。

## 5. 财富、费用与继续价值：唯一计量口径

线性合约以 USDC 计量。I 为有符号基础资产数量；在模拟中使用自融资等价现金 C_syn：

    买入 q @ p：I' = I+q；C_syn' = C_syn-pq-fee
    卖出 q @ p：I' = I-q；C_syn' = C_syn+pq-fee
    资金费/其他已确认现金流：只记一次到 C_syn
    W_mark = C_syn + I × mark

C_syn 是经济恒等式，不是期货钱包或初始保证金。生产账本仍按交易所已实现盈亏、开仓成本、结算和保证金语义核对；结算重置成本基准时同步调整，不重复记录收益。

退出价值 X_close(I,D) 按排除自己的可执行盘口、退出数量、交易费用、可见深度缺口、执行时延和停机风险计算。立即可执行财富为 W_close=C_syn+X_close。它是估值，缺少未来深度时不能称为已实现财富。

生产控制采用：

    J_t(a;H) = E[ W_mark(t+H)-W_mark(t) + V_cont(t+H,S_{t+H}) | S_t,a ]

V_cont 是相对于 W_mark 的“未来额外净价值”，包含库存、仍在场订单、未决命令和余下风险预算。不是总财富，不再次添加 W_mark。普通滚动窗口不假装必须立即平仓；真正结束交易时用退出/恢复策略给出边界值。

固定会话终点 T 的边界可写为：

    V_cont(T,S) = E[最终退出和未知订单处置后的净财富 | S] - W_mark(S)

持续运行时采用半马尔可夫平均收益/差分价值定义，比较 E[ΔW - gΔt + V(S')]，g 是该策略的估计长期净收益/时间。不混用不同动作时长的裸收益。一次 MPC 中所有动作使用同一个 H 和尾部定义；改变 H 是计算精度选择，不是为某动作挑更有利的结算窗口。

资金费在实际结算时刻按当时持仓与交易所结算规则记账；线性合约的常见符号为 -I×结算名义价格×费率，正费率时多头支付。预测期间对结算持仓和未知费率联合取期望，最终以账户收入证据核对；不固定假设每八小时结算，也不把预估费用与已结算费用同时扣除。

收益分解仅用于解释：成交价差、成交后价格变化、库存重估、手续费、资金费、主动退出、运行成本。Markout 若已由价格路径计入，不能再作为独立“毒性费用”扣一次。真实费用入账后不能又减预估费用。

期望永远满足 E[A+B]=E[A]+E[B]。多单联合控制不可分离，是因为动作改变成交/价格的联合分布、保证金约束和非线性继续价值，不是因为期望不具有线性。

## 6. 联合模型的因果结构

    原始有效观测
      → 共同观测似然 / 延迟交付模型
      → Hawkes 记忆 + 变点/参数后验 + 队列后验
      → 同一批未来市场事件与数量标记
      → 盘口、所有订单的成交、价格、库存、保证金同时演化
      → 单一财富目标和风险约束
      → 联合动作计划
      → 真实私有回报更新事实并校准模型

只允许一套主联合转移 K_θ(S',observations | S,a)。每个模型是 K 的组成或条件投影，不是多个独立意见投票。用相同历史做多个特征可以；把同一成交方向的 Hawkes 似然、BOCPD 方向似然、Markout 标签当独立证据相乘不可以。

采用生成分解：潜在市场事件和标记 → 机械盘口/排队变化 → 带聚合与传输时延的公开观测；自身命令和匹配 → 私有观测。深度和 trades 的联合似然可按 p(trades|过去) × p(depth|trades,过去) 分解，不能使用两个不兼容的独立原因过程重复消耗同一深度。

小参与者近似仅作用于外部市场反应：

    K_external(D'|D,a) ≈ K_external(D'|D)

自己的排队、成交、账户、撮合占用和主动退出仍随动作变化。自己改善最优价、占据薄价位或大量撤挂时，近似可能失效；不能把模拟订单插入历史盘口后仍把所有历史成交量完整分给原市场及自己两次。

## 7. Queue-Reactive Marked Hawkes：保留为核心

### 7.1 变量与计算

基础潜在事件为两侧的主动消耗、新增、非成交移除；价格移动由队列耗尽、价位新增与补充深度共同产生，不额外抽一次同源跳价。需要外生参考跳变时，将它作为明确的共同事件原因。

事件 e 的强度：

    λ_e(t) = μ_e(φ(D_{t-}),z_t) + Σ_j Σ_k A_ejk h_jk(t)
    dh_jk/dt = -β_k h_jk
    事件 j 到达并带数量 v 时：h_jk ← h_jk + β_k g_j(v)
    g_j(v)=v/(v+s_j)，在 [0,1]；s_j 从数据估计

λ 单位为 events/second，h 同单位，A 为无量纲激励系数，β 为 1/second。μ 使用 μ_cap×sigmoid(w·φ) 的有界低维链接模型，μ_cap 与 w 由受约束拟合估计；该上界限定模拟器，不用于丢弃真实极端观测。几何输入包括价差、深度形状、交易流、参考基差和已识别的拥堵。特征只能使用事件前状态。

记忆尺度 β、核数量 K、稀疏连接 A、标记分布和基准项均由时间外预测和计算成本选择；不固定为 100ms/1s/5s。收缩估计可以令某条激励接近零，这不等于从架构删除 Hawkes。

稳定性约束明确限定模型类：对非负核、统一有界基准、g≤1，使用所有允许状态共同支配的核矩阵 B_bar，要求谱半径 ρ(B_bar)<1；数值余量来自精度合同。仅检查每个 regime 各自谱半径，或只使用 softplus 保证正值，都不足以证明切换系统稳定。该约束不证明真实市场平稳或队列遍历。

QR-Hawkes 对盘口状态和历史流的联合建模有原始研究依据，但其 Eurex 结果不是 Binance 盈利证据。[S12]

### 7.2 不能伪造 L3 事件

Binance L2 只给批次净深度，聚合成交不等于原始委托到达。对潜在新增/撤单/消耗路径 ξ，观测似然应为：

    p(y_b|past) = ∫ p(y_b|ξ_b,delivery) p_θ(ξ_b|past) dξ_b

标记量主体采用自适应分段离散概率质量，按数量与决策敏感度细化，联合保留方向、消耗和补充关系；尾部保留未充分识别的质量与压力范围，不将最大历史量当成物理上限。

不把一条 aggTrade 当一个原始市场单，不把负 depth delta 当撤单次数，不把每个 100ms 桶的计数直接当精确独立 Poisson。后者只能作为明确命名的近似/对照，其近似误差必须测量。

实施采用双层：

* 离线参考：潜在路径数据增强与粒子/稀疏状态桥接，检验可识别性；无法识别的撤单细分保持后验相关和区间。
* 在线：Rao–Blackwell 化过滤，队列离散部分用稀疏算子，少量潜在事件/交付假设自适应扩展；预算不足时合并并记录尾部质量。基于已见批次的 h_obs 可以作经过验证的投影近似，制品必须声明它不是不可见经济事件的精确 h。

不能宣称仅凭公开 L2 已辨识出真实撤单率。潜在参数若预测等价而经济决策敏感，应增加保守情景/自有成交证据，不能选最有利的一组。

### 7.3 训练、更新与失效

对可精确观测的连续事件，负对数似然包含 ∫λdt - Σlogλ 及标记项；对聚合数据使用上面的边际似然或标记为近似的估计。学习目标是预测，不训练买卖动作。

参数不确定性以受约束拟合、时间块重采样与过滤假设的集合表达；这属于工作后验近似，不声称 EM 点估计或重采样集合是精确贝叶斯后验。

热路径每事件更新 h 和过滤状态；参数用在线统计累积、后台增量 EM/正则化似然估计更新。核阶数和结构通过走步留出、复杂度惩罚、尾部校准及净价值消融确定，不每条消息重新训练。

模型候选通过合法性、样本外校准、决策敏感性、尾延迟后原子切换。新参数的 h 必须由历史重新暖机或明确变换，不能把旧 β 的记忆直接交给新 β。不通过则保留旧制品或停加风险，不能自行更换成未经验证的新策略。

## 8. 隐状态、BOCPD 与自适应：保留推断，删除人工倍率

BOCPD 维护距离最近结构变化的 run length r 及其参数后验；流动性/波动隐藏状态 z 用有限状态条件混合表示。状态数、持续性和变点 hazard 由数据及模型选择确定，不预设“牛/熊/震荡各一个倍率”。

联合递推：

    b_t(r,z,θ,queue,h)
      ∝ p(y_t | r,z,θ,queue,h,past)
        ∫ p(r,z,θ,queue,h | previous) b_{t-}(previous) dprevious

新数据只通过共同观测因子计入一次。变点时改变参数先验和不确定性，不重置事实库存、已确认队列事件或真实资金。Hawkes 短期聚集、慢参数漂移和结构变化可能混淆，需联合消融和可识别性检查。

标准 BOCPD 的精确性只适用于其原假设；在此耦合 Hawkes/隐藏队列/延迟的系统里使用的是有截断的近似过滤，不宣称完整精确贝叶斯。[S13]

在线保留高后验质量的 run-length/状态，合并尾部并记录被压缩质量和决策变化。误差太大时扩计算或停止新增风险，不把低概率假设永久删光后报告“高度确定”。

HMM、IMM、softmax 是表示或计算方法，不天然违背连续控制。生产选择上述单一联合过滤；不再另放一个基于相同证据的 IMM 投票器。微价格、不平衡、波动率是条件特征/诊断，不直接决定价差和仓位倍数。

## 9. L2 贝叶斯队列：后验不能冒充排队真相

对每个本地订单维护前方外部量 A、后方量 B、已确认剩余量 R、可能插入时点和订单代际。共享价位、同侧深层订单的先后关系必须耦合；不能把多张订单的 A 独立采样。

公共盘口可能尚未反映自己的新单或撤单。维护自有流动性的发布时间区间：只有能对齐的自有数量才从外部深度确定扣除，其他情况保留上下界；不能无条件减掉本地所有 Live 数量而制造负深度。

新单插入时间由发送、可能生效、ACK/私有 NEW 区间和同期市场事件积分，得到 A 的初始分布。ACK 到达不是插入时点。已经确认排队后新增外部量通常进入后方；在该规则适用的队列里不能随意加到前方。

给定普通主动消耗 v，先消耗前方，再成交自己，最后影响后方：

    f = min(R, max(0, v-A))

更深价位只有更优价位被消耗之后才能获得剩余流量。多张自有订单要按可能的实际优先关系共同处理。非成交移除 c 的前方份额不是常数 0/0.5/1；采用条件分布 p(c_a | c,A,B,age,geometry,θ)，支持 0≤c_a≤min(c,A) 并满足总量约束。

L2 净变化不能唯一分解为新增、撤单和成交。用观测桥约束合法潜在组合，不用 max(-Δdepth-trade,0) 冒充确定撤单。有限快照外的数量未知，不当零；重新出现的价位不一律当新出生。

表示采用稀疏 PMF/分段概率质量，前方接近零、可能部分成交和决策临界处细分，其余自适应合并；不固定 18 假设或固定粒子数。合并误差以首达概率、成交量和动作价值变化监测，数学可证明的界与经验校准误差分开记录。

私有成交是关键约束：已成交 f 说明对应服务路径必须可达。没有成交也提供信息，但取消、观察开始时点、断线和策略选择造成的信息性删失必须纳入；不能把所有未成交撤单当成自然“寿命结束”。

## 10. Fill CTMC：保留局部求解器，限定精确性

条件队列状态包括前方量、剩余量、累计成交、相关队列顺序和命令状态。对一个条件冻结的有限状态模型：

    Q_xy = Σ_e λ_e ∫ 1{Φ(x,e,v)=y} p(dv|e,x)
    Q_xx = -Σ_{y≠x} Q_xy
    P(Δ)=exp(QΔ)

全成交和成功撤销是不同吸收结果；部分成交状态必须保留。采用 uniformization：

    ν ≥ max_x(-Q_xx)，P_bar=I+Q/ν
    exp(QΔ)=Σ_{n≥0} exp(-νΔ)(νΔ)^n/n! × P_bar^n

截断 n 由 Poisson 尾质量误差预算决定，不固定迭代次数。若 ν=0，转移为恒等。自循环/奖励事件也必须计入标记或状态，不能因不改变队列而丢掉真实费用。

完整 Hawkes 记忆持续衰减，延迟可能非指数，强度随状态变化。因此全系统通常是带连续状态的分段确定性过程/半马尔可夫过程，不能直接对一个固定 Q 做 exp 后称精确。实际在线分段更新 Q，细化时间/状态以控制近似误差；参考侧使用共同事件模拟核作校验。

对于多单联合成交，CTMC 条件在共同事件/状态路径上求解，或对小联合状态直接求解；不把边际 P(fill_i) 相乘。CTMC 是事件核的计算后端，不是第二套独立成交世界。

## 11. 条件价格、Markout 与小账户冲击

生成盘口后，mid、best bid/ask、退出 VWAP 都由该盘口获得。队列耗尽引起的价格移动与成交共用事件。跨档补充、价位空洞、参考资产价格创新及稳定币基差在条件转移中建模；未知深度显式保留。

诊断 Markout：

    M_s(h,f)=E[s × (P_ref(t_fill+h)-p_fill) | fill amount=f, state, action]

s=+1 为买、-1 为卖。P_ref 的定义和费用口径必须随报告记录；可执行 Markout 使用对应方向、对应数量的未来退出价格。诊断 horizons 由评估需要设置并标明，不作为固定 TTL。

直接 Markout 回归作为校准/挑战者；若用于修正联合核，须通过一致的条件重加权或替换条件分布，不能给原路径收益再叠加一笔“alpha”。

小账户的第一单位成交概率在无自身冲击、同价同队列条件下可能不随总挂量变化；全部成交概率、成交量分布、尾部持仓和退出成本才明显依赖 q。不能为了得到漂亮的内点最优额，强行制造一个随 q 下降的首次成交率。

若单位净价值为正、边际成本近似常数且约束未起作用，最优量完全可能在可行上界；若为负则可能为零。100.5 或 248.4 不是必须出现的形状，只是允许的结果。

不建大型被动市场冲击均衡/propagator 控制层。保留三项：主动退出 book walk、自己的订单对匹配的机械影响、价格改善/占比/撤挂频率的条件模型误差诊断。小参与者适用上界从规模分层的误差证据求得，不写死“盘口 2%/成交量 5%”。未经真实规模支持不能外推到大单；样本观察到相关性也不能直接声称识别因果冲击。

## 12. 执行与交付延迟模型

分开记录：发送→交易所生效、发送→ACK、撮合→私有回报、市场发生→公开批次、本地排队→写 socket、intent 落盘时延。条件变量包括请求类型、连接、最近拥堵、市场强度和限流状态。

使用带区间/右删失的分段危险率模型和共享拥堵隐变量；分段节点由训练数据与留出误差选定，条件项以正链接回归估计。仅有发送与 ACK 不足以精确确定生效时间；未回请求不能当无限延迟样本或失败样本。分布尾部由实测及故障场景约束，不只用平均 RTT。

撤单竞态估值：

    P(T_fill < T_cancel_effective | joint market,queue,latency belief)

延迟与波动/流量相关，不能独立抽一个平静时延覆盖剧烈行情。同一连接的一批命令也不能全部独立抽样。

模型用于预计经济后果；安全层对未决命令保留所有协议上可能的结果，不因为模型给某结果低概率就释放资金。故障恢复与正常随机时延分别建模，不能把长时间失联当普通分布尾部继续加仓。

## 13. 风险：一个预算体系，三种不同约束

### 13.1 硬事实和协议不变量

交易权限、合约状态、过滤器、准确单位、有效账户模式、唯一执行者、日志可恢复、当前规则版本、已知请求容量必须满足。盘口失序、私有仓位不一致、未知模式、日志不可用时禁止增加风险。这些不能由盈利预测覆盖。

未决命令使用协议可达集合 U：未知新单可能未进入、已挂单、部分/全部成交；未知改单可能旧版本仍有效、新版本有效或交易所取消。对单张原生改单，旧新结果互斥，不把它当两张可同时成交的订单；cancel+new 重叠则确实可能两张都在场。

    I_reachable = { I_confirmed + Σ_i side_i × future_fill_i
                    : 路径满足订单代际、已知累计成交和协议因果关系 }

不能把买卖两侧尚未发生的成交直接净额抵消。先检验单边最坏可达敞口，再检查买卖先后成交、改单/撤单、资金变化的路径前缀；终点净仓位为零不代表中途保证金可行。

### 13.2 模型相关的尾部约束

给定模型不确定性集合 Θ_t 和规定的压力范围，计算：

    L_path = max_u [受保护财富基准 - W_close(S_u)]
    sup_{θ∈Θ_t} ES_α(L_path | action) ≤ 剩余尾损预算
    压力路径上逐仓权益 - 维护保证金 - 退出需求 ≥ 0

ES 为 Expected Shortfall，可用 min_η{η+E[(L-η)+]/(1-α)} 求得。α、保护财富基准和容忍金额属于 RiskMandate；θ 的不确定性由估计与覆盖验证形成。不要同时用多套没有口径的 uncertainty penalty、toxicity multiplier、inventory multiplier重复压量。

损失预算、回撤基准和未来资金费义务进入控制状态；滚动 H 时不能把已用预算重置。新的利润是否增加风险委托由委托条款决定，不由模型自动复利。统计尾损、压力测试和执行停止线都不是“亏损绝不超过此数”的保证：缺口、停机、强平费用或模型遗漏可能越界。

在未知市场所有未来路径上要求损失绝不越界，通常只会得到不交易或无法满足的合同。本文明确使用有限声明的压力域和统计约束，同时保留系统故障风险，禁止声称有限情景等于绝对安全。

### 13.3 保证金和退出能力

读取真实账户档位与 notionalCoef，维护保证金以当前档位公式和账户结果核对；常见分段结构为 MMR(N)=r_bracket×N-cum，不能使用 exchangeInfo 中标记 ignore 的比例。初始保证金、开放订单占用、逐仓钱包、未实现盈亏、费用及资金费分别处理，不统一近似为 gross_notional/固定杠杆。

当前 availableBalance 是证据之一，不能替代潜在成交后的占用预测。规则不确定或账本与交易所不一致时不放大。强平价格来自账户字段并交叉校验，但不能当准确止损成交价。

标记价驱动保证金，交易盘口驱动退出，两者须联合压力测试；USDC 脱锚也可能损害美元计价资本。另报 USD 等价风险，不能把 USDC 数量未下降等同于美元保值。

账户级 ADL 队列与 symbol-level ADL 风险不同；它们是风险信息，不是可直接当精确概率的数值，也不能替代持仓和深度审核。

## 14. 价格、数量、订单数的实际求解算法

### 14.1 合法定义域

价格 p 是 filters 允许的整数 tick；数量 q=k×stepSize，k 为整数且满足当前订单类型的最小/最大数量、名义和价格限制。经济名义 n=pq。因此 100.5/248.4 USDC 可以出现，但不保证每个币、每个价位都能精确表示。

对当前组合 O 和动作 a，计算 ΔJ(a)=J(O 经 a 形成的执行过程)-J(O 保持过程)。ΔJ 包括重排队、延迟、费用、资金、库存和尾部处置；不是新订单单独的收益。

增加一个 lot 的边际：

    Δ_k J = J(q+(1 lot),其他动作)-J(q,其他动作)

约束优化中的保证金/尾损/请求影子价格来自约束的边际价值或对偶解；不是手工填写的库存厌恶 gamma。没有严格对偶条件时只称局部敏感度，不宣称全局影子价格。

### 14.2 候选范围与组合搜索

每次使用上一轮可行解 warm start。首先构造零新增、保留、取消风险单和必要减仓这些可验证基线，然后加入：

* 现有价位及合法最优价、价差内价位、覆盖范围内的有效外部价位；
* 当前数量、最小合法量、可行边界、已知成交/标记分布与保证金档位的断点；
* 订单价格移动、任意合法数量变化、增加/删除一张单、同侧拆分/合并、双侧成对调整；
* Keep、原生 Amend、先撤后挂、可行的短时重叠替换和减仓路径。

候选断点用于加速起点，不能替代完整合法数量域。对有希望的整数区间自适应细化：小区间精确枚举，其他区间先求松弛/采样，再验证相邻整数、边界与不同初值。函数不保证凹或单峰，不默认二分、黄金分割或一次梯度即全局最优。

按共享随机事件/同一条件转移比较动作，减少比较噪声；独立留出路径评估最终选择，降低“在噪声中挑最高”的选择偏差。概率估计误差、模型误差和整数搜索误差分别报告。

每次添加订单时评价“增加这一张对整个组合的增益”，包括对已有同侧单的流量分配和资金竞争。只枚举逐单加减可能错过组合协同，因此还做双侧/同侧块更新和有限联合邻域搜索。若要宣称指定小模型全局最优，必须与该完整有限模型的穷举/可靠上界一致。

默认不预设两层或四张。生产容器仍需最大容量，取交易所限制与压测可承载容量的交集；这是实现限制，达到时记录因容量未搜索/未执行的机会，不把它美化为经济最优订单数。

### 14.3 上界与提前停止

只有能证明对“当前声明的有限模型”有效的上界才可用于 branch-and-bound 剪枝。移除共享资金约束、使用乐观成交与价格支持包络可构造松弛上界，但需覆盖尾部和所有组合项。无界价格分布下不能假造有限收益上界。

无法证明上界的区间只允许优先级排序和暂缓搜索；日志记 search_gap=unknown，不把没搜索当不值得。价格覆盖之外同理：未建模不等于零价值；先补数据/支持域，不能宣称全球无机会。

达到计算截止时间时返回最新已通过安全审核的完整动作计划；无改善证据则保留仍安全的 incumbent，安全不成立则执行撤单/减险。不得把半算完的数量或未评估的跨单组合发出去。

### 14.4 100.5 → 248.4 的含义

只为核对求解接口，设合成市场 p=1,000、stepSize=0.0001，即名义步长 0.1；构造 J_t(n)=a_t n-b n²，b=0.000001：

    a_t=0.000201 时，合法最大点 n=100.5
    a_{t+1}=0.0004968 时，合法最大点 n=248.4

这是人为构造的算术例子，不是 Binance 参数、不证明真实 J 为二次函数，也不是要把二次函数用于生产。真实数量由联合转移与约束计算。

对已有 100.5 订单，还要比较保留、增量新挂、Amend 到新总量与替换。旧队列价值可能令“目标最优新单 248.4”仍不足以支持立即修改已有订单。数量建议与执行动作分别记录。

## 15. 继续价值、订单寿命与求解时域

继续价值从同一模型和一条明确可执行的后续策略 π 得到。实现顺序是：小状态离线动态规划参考 → 有限预算共同事件 rollout → 低维价值缓存/插值。价值拟合只逼近已定义 π 的净价值，不训练动作网络；若尾状态越出支持域则扩展模拟或使用保守退出价值。

π 的动作必须读取当时模拟中已交付的观测；不能看到未来真实库存/队列再作决定。库存优先向低成本 Maker 修复，是否等候由继续价值与约束决定；必要时主动减仓。不用固定“库存超过 30 秒必清”，也不让短 H 永久隐藏退出风险。

H 从命令生效、首次/部分成交分布、关键资金费时刻、状态混合和尾值误差出发自适应扩展，直到价值/动作稳定或计算预算耗尽。同一决策的候选使用共同终点。无法证明尾值误差时报告经验误差，不伪称数值收敛等于经济正确。

退出边界不允许把未决新单、撤单或残余仓位归零；尾部必须继续解析它们，或计入明确的保守处置估值。若假设市场始终可退出，与故障情景分开报告。

订单经济停止时刻：

    τ_manage = inf{t：存在更优可行管理动作，或当前订单已不安全}

τ_manage 是发出管理请求的时刻，实际撤销由延迟与撮合竞态决定。不存在统一固定 TTL。独立 stale-data/lease/deadman 截止时间属于故障保护，由失联风险、网络测量、撤单预算与协议约束确定，不能无限随模型放宽。

## 16. 自适应不是每个模型各自调一个倍率

| 更新对象 | 触发和计算 | 约束/输出 |
|---|---|---|
| 事实与预留 | 每个有效私有/公共事件、请求结果 | 精确增量与可达集合，不等模型 |
| Hawkes/队列/隐藏状态 | 每个有效观测与无事件暴露 | 联合后验、概率质量与支持域 |
| 延迟与拥堵 | ACK、私有事件、右删失请求 | 条件时延分布及共同拥堵状态 |
| 统计参数 | 后台累积似然和变点证据 | 候选制品；通过验证才切换 |
| 数量/报价/订单组合 | 价值界失效、事实变化、风险变化、计算信息价值 | 重新求解或认证仍可保留 |
| 合约/保证金配置 | 慢层证据与可安全切换时机 | 不在快路径频繁切换 |
| 风险剩余额度 | 已确认损益、费用、持仓估值与委托规则 | 可用空间更新，不擅自改风险偏好 |

例：连续主动卖出到达 → Hawkes 卖流强度与标记尾部更新 → 同一队列后验前方消耗、Bid 部分成交概率上升 → 同一路径价格下行及库存尾损变大 → 优化器重新比较减小 Bid、下移价格、保留旧单、扩大安全 Ask 或减仓。若拥堵同步上升，取消生效更慢；若结构变点后验上升，参数不确定性增大。最后私有真实成交修正事实与模型。全过程只计算一次现金流与约束，不是连续乘几个折扣。

重算调度比较预计求解带来的价值改善与计算/延迟成本；这种信息价值估计本身有误差。无可靠界时在最新快照上重算；允许合并过时的“求解请求”，不允许丢弃订单事件或盘口增量。

经济自适应不能更改安全事实。模型失效时没有万能“低风险档位”：撤掉依赖失效模型的新增风险，保留可以证明可行的订单/减仓路径；必要时停止。

## 17. 数据合同：获取什么、谁消费、异常怎么办

### 17.1 连续输入

| 输入 | 必须保留的内容 | 消费者 | 失效/不一致处理 |
|---|---|---|---|
| 执行合约 diff depth | U/u/pu、绝对价量、E/T、epoch、接收时刻、coverage | L2、队列、联合转移、安全 | 序列断裂封存该代际，停新增并重建 |
| aggTrade | 聚合 ID、价格、q/nq、方向 m、交易 ID 范围、E/T | Hawkes 观测桥、标记、队列 | 去重、缺口标记/补数；缺失期间不训练为零流 |
| 单 symbol bookTicker | 最优价量、更新标识、接收时间 | 新鲜度、条件价格、交叉核验 | 不覆盖序列确认的主 L2；矛盾进入时序不确定 |
| markPrice/指数/资金费时间 | mark/index、当前资金费估计、nextFundingTime | 保证金、现金流、价格基差 | 新鲜度失效停扩大库存 |
| 参考 USDT 永续及 USDCUSDT 现货 | 独立流、单位、事件/接收时刻 | 条件价格与脱锚诊断 | 缺失时使用经过验证的降级模型 |
| ORDER_TRADE_UPDATE | orderId/clientId、执行类型、状态、累计/本次量、tradeId、费用、修改信息 | 订单事实、账本、恢复 | 合并增量；冲突冻结并查询 |
| TRADE_LITE | 自有成交识别、数量、价格、关联 ID | 快速敞口 | 与完整事件去重；缺费用不阻止承认数量 |
| ACCOUNT_UPDATE | 变化的余额/仓位、原因、资金费/结算信息、时间 | 账务、保证金 | 增量应用，缺项不是零 |
| 账户配置、listenKeyExpired、Margin Call、ADL/强平/结算事件 | 原始类型与对应字段 | 安全、规则、恢复 | 不依赖 Margin Call 才减险；未知关键枚举隔离 |
| 合约状态/规则、Algo 更新 | 标的状态、条件单身份与生命周期 | 能力、孤儿订单排查 | 停用不支持的产品/订单，不静默忽略 |
| 请求结果/限流/本地健康 | reqId、原始错误、计数、落盘/CPU/队列延迟 | FSM、限流器、延迟模型 | 按结果确定性分类，不通用 retry |

普通 depth 不包含 RPI；aggTrade 的 nq 为不含 RPI 的普通成交量，q 为总量。普通队列消耗不能直接用全 q；q-nq 作为独立观察差异。缺字段须按当时版本处理为未知，不能回填成零。RPI 观察也不代表本策略能进入该队列。[S04][S05]

使用单 symbol bookTicker；全市场 !bookTicker 的当前文档更新频率为 5 秒，不能代替低延迟单合约流。depth 的 100ms 是交易所提供的观测粒度，不是本机具备 100ms 内完整逐单真相。[S04]

### 17.2 冷数据、恢复与规则

所有版本路径由 CapabilityManifest 固定并测试。下表是本设计必须实现的能力，不代表当前源码已支持。

| 能力 | 选用接口/来源 | 用途与校验 |
|---|---|---|
| 时间/规则/初始盘口 | /fapi/v1/time、exchangeInfo、depth | 单位、过滤器、状态、深度对齐 |
| 费用/模式/配置 | /fapi/v1/commissionRate、accountConfig、symbolConfig、positionSide/dual、multiAssetsMargin、feeBurn | 实际权限、费用资产、隔离模式核验 |
| 资产与持仓 | /fapi/v3/account、/fapi/v3/balance、/fapi/v3/positionRisk | 钱包、逐仓、占用、成本基准与仓位；缺字段使用明确的兼容查询 |
| 保证金档位 | /fapi/v1/leverageBracket | 档位、用户系数、维持保证金 |
| 订单查询 | /fapi/v1/openOrders、order、allOrders、orderAmendment | 所有普通开放单及具体未决命令 |
| 成交/收入 | /fapi/v1/userTrades、income | 去重补单、费用/资金费/结算账务 |
| 资金费 | /fapi/v1/premiumIndex、fundingRate、fundingInfo | 当前预估、历史结算、费率范围/间隔变化 |
| 交易和账户限制 | /fapi/v1/apiTradingStatus、rateLimit/order、响应头/WS rateLimits | UFR 等量化限制、请求预算和恢复时间 |
| ADL | /fapi/v1/adlQuantile、symbolAdlRisk | 账户位置与标的风险分开使用 |
| 条件单 | 当前 Algo open/query/cancel 能力 | 不主动使用也须查出遗留条件单 |
| 命令 | WS order.place/cancel/modify/status；REST /fapi/v1/order | 主 WS、恢复/应急 REST，共享同一命令控制 |
| 保护/资金配置 | countdownCancelAll、positionMargin/history、leverage、marginType | 独立生命周期、确认后才改变可用资源 |

行情统计类 klines、全市场持仓量、long/short ratio 等不因“官方有”就订阅热路径；只有独立样本外增益时加入。tradingSchedule 针对 TradFi 会话产品，本版加密永续范围不需要据此开闭交易。[S06]

### 17.3 版本与请求合同

每个端点记录：方法、path、环境、鉴权、签名排序/编码、参数类型、精度、互斥项、响应变体、错误确定性、权重、限频维度、幂等范围、历史保留范围、所有者、fixture/test ID、文档与核验日期。

不要把 pricePrecision 当 tickSize、quantityPrecision 当 stepSize；原始十进制字符串精确解析并保留原值。exchangeInfo 中 ignore 字段不作为风控公式。[S06]

实际账户费率、杠杆档位、账户模式与量化限制以账户 API 为准，示例响应不是默认参数；零手续费不能由历史宣传材料推定。[S07]

收入补数按 startTime/endTime 重叠窗口和稳定身份去重；2026-10 的变更已移除 income 的 page 参数。遇到同毫秒数据多于返回容量且无可用游标，不能不断切时间并声称完整，需使用受支持的导出/人工账单补齐，保留缺口标记。[S01]

## 18. 序列、聚合、重连与数据持久性

L2 启动流程依据 USDⓈ-M 当前规则：先缓存增量，取快照，丢弃 u<lastUpdateId 的消息；第一条必须 U≤lastUpdateId≤u，后续 pu=上一条 u。数量为绝对值，零删除；删除不存在价位不自动算错误。不能套用其他交易所或 Spot 的序列判断。[S03]

消息先解析/校验整条，再原子提交所有价位；不可暴露半条更新的盘口。新 snapshot 构成新 coverage，远端未覆盖价位不认定为零。重连各 epoch 独立 bootstrap，切换时明确当前事实版本。

交易重复按源标识去重，缺口补数只恢复训练/历史完整性，不把补回的旧成交当新行情触发追单。正在断档的时间段不是无事件暴露，不能使强度被错误压低。

公共流使用当前 /public 与 /market 路由；私有用户流为 /private。交易 WS 是独立 ws-fapi 服务，不混成同一连接。协议心跳和连接生命周期由各自能力合同管理，不能把一种连接的 ping 规则套到所有流。[S02][S08]

私有 listenKey 当前有效期为 60 分钟，连接有生命周期；续期/轮换由独立任务完成，剩余有效期不足和续期结果不明时提前禁止新风险。仅同连接、同事件类型的顺序保证不能提升为跨流总序。[S09]

原始帧先分配本地不可变序号进入有界记录队列；新交易 intent 引用其依赖的持久化水位。日志 worker 对依赖原始输入与 intent 完成 durable ACK 后才允许增加风险的网络发送。允许 group commit，但累计落盘时延进入执行模型。

磁盘满/日志损坏时不继续新增风险；已有账户的紧急撤单、交易所 deadman 和经专用应急路径的 reduceOnly 不应因“无法写新交易日志”而永久被阻塞。该应急例外记录尽可能多的独立证据，随后必须完整恢复对账，不能用于普通交易绕过 WAL。

输入队列溢出不静默丢 depth 或私有事件：封存缺口、停新增、恢复快照/账务。过时控制请求、展示指标可以合并。压缩、列式研究导出和指标写入都在热路径之外。

## 19. 执行器、原生改单与幽灵订单

### 19.1 两条状态轴

交易所订单事实轴：Unknown / New / PartiallyFilled / Filled / Canceled / Expired / Rejected 等实际枚举。

本地命令轴：Prepared → Durable → Sent → Pending → Confirmed / DefinitivelyRejected / Unknown → Reconciled。

一张 Live 单可以同时有 CancelPending，不允许把它直接标成 Canceled。终态累积成交不可回退；旧代际 ACK 不能覆盖新状态。每张订单一次只发一个管理命令；全账户也要有共享资源预留，避免两张单各自耗尽同一预算。

标识分别维护：持久化本地 intent ID、clientOrderId、exchange orderId、WS request ID、modifyId、tradeId、代际。clientOrderId 的交易所唯一性范围不等于永久 exactly-once；重启使用持久计数/命名空间避免复用。modifyId 仅用于关联，不保证幂等。[S01][S10]

### 19.2 原生改单的完整含义

原生 LIMIT 修改会重新排队；quantity 按总量解释，发送前重新核对累计成交。部分成交后目标总量不大于已成交量、以及 GTX 修改成可立即成交价等情况可能导致取消，不能统一当作“修改被拒，旧单保留”。modify 的 reduceOnly 校验字段不能把普通单变成减仓单。[S10]

数量增加既可以 Amend 原单，也可以在同价新增后排单，保留旧单优先权；减少数量需要比较合法修改、撤单和保留的价值。原生修改和 cancel+new 都在同一个延迟/队列模型中比较，不默认其中之一永远更优。

每个计划必须审核所有中间步骤。例如“先发新买单，后撤旧买单”若双单同时成交会超预算，计划整体拒绝；不能只审核理想终态。顺序替换只有确认撤掉剩余风险后才释放预留。

不假设 GTX 下 STP 必然生效；当前 FAQ 明确 GTX/FOK 不生效、修改相关 STP 有额外限制。因此本地还要检查所有在场、未决和条件触发可能造成的自成交冲突。[S11]

### 19.3 结果确定性与重试

503 必须按实际错误含义分类；明确 UNKNOWN 的响应可能已经成交，不能直接重发。查询、私有回报和本地持久命令一起解析。429/418、身份/模式/参数错误、系统过载分别处理，不能通用指数重试全部错误。-1008 对符合条件的减仓/撤单保护不等于所有故障或限频都能豁免。[S14]

| 异常类别 | 保留什么风险 | 唯一恢复路径 |
|---|---|---|
| UnknownSubmit | 全部未确认可成交量及占用 | 查具体订单、开放单、成交和仓位，禁止目标重复下单 |
| UnknownCancel | 原单剩余量仍可能成交 | 累计成交合并，查询终态，确认前不释放 |
| UnknownAmend | 旧/新/取消的互斥结果集合 | 私有修改事件、order 查询、修改历史联合解析 |
| OrphanOpenOrder | 交易所发现的全部剩余风险 | 停新单，识别所属域，撤销/接管后核对 |
| StaleLocalLive | 本地 Live 但查询缺失 | 不凭缺失断言取消，检查历史/成交/保留期限 |
| OutOfSyncPosition | 最宽可信库存区间 | 订单/成交/资金/持仓联查，禁止方向性补仓掩盖差额 |
| Partial fill during cancel | 已成交立即入敞口，余量继续预留 | 去重合并后处理余单，不回滚 fill |
| Reduce rejected/partial | 原持仓及残留订单 | 刷新真实仓位和过滤器，重算合法减仓 |

订单 not found 不是万能的“不曾存在”证明，尤其历史记录有保留期限、索引有延迟、旧请求仍可能生效时。安全层可以长时间保留未决集合；无法取得充分证据时停止自动恢复，而不是设置一个超时后清零。

### 19.4 TRADE_LITE、完整成交与账本

统一成交身份通常为 (account,symbol,tradeId)，根据实际 schema 处理缺失/特殊交易标识。两种消息的同一成交只增加一次累计量；完整事件补费用、角色、已实现盈亏，不再次增加数量。累计量与逐笔之和暂不一致时保留 gap，不拿较小值覆盖较大已确认事实。

ACCOUNT_UPDATE 是账户增量证据，不和成交逐笔账目盲目相加。建立余额/成本基准的预期变化与权威快照核对，识别 funding、结算、转账、强平/ADL 等原因。未知金额资产留为未估价负债/资产，不按 1:1 随便折算。

## 20. 启动、故障恢复、减险与关机

启动状态序列：Boot → Recovering → ReadOnlyReady → ModelReady → Trading。只要事实合同不成立即进入 Recovering/ReduceOnly/Halted，不由模型评分切换。

恢复过程：

1. 获取唯一执行 lease；停所有新增风险。读取 durable journal、未结命令与配置版本。
2. 建立私有流并缓存；查询账户模式、余额、逐仓仓位、所有普通开放单与条件开放单。
3. 补齐本地高水位之后的成交、收入、修改结果；使用重叠窗口和 ID 去重。
4. 将查询期间到达的私有事件合并，核对累计成交、仓位、钱包和剩余订单。REST 并非原子快照，不能“按一个时间戳截断”就认为一致。
5. 对仍有歧义的订单单独查询；必要时安全撤单并再次核对。持续变化时保留区间，不伪造稳定快照。
6. 完成行情重建、规则/费用更新、模型暖机、资金预留和 deadman 验证，写恢复证据后才解除新增风险锁。

停机/断线前后不能只看本地订单列表；专用账户中陌生普通单、Algo 单、人工单都是实际风险。若账户有外部活动，撤销本策略的独占假设并停机，不能偷偷替其他程序管理资金。

独立风险路径先阻止新增、撤掉增加风险的挂单，然后对已确认或协议可安全约束的持仓执行 reduceOnly。正常比较 Maker 修复与 IOC 退出；风险已失守时可以支付费用减险。无法确认净方向时不盲目发普通反向单；使用已验证的 reduceOnly 语义和对账。

极端行情中行情失效并不意味着已有库存安全。应急路径可在明确证据下选择受保护的 MARKET 减仓，并继续核验；市场保护范围、流动性缺失或交易所停机仍可能导致无法全部退出。

countdownCancelAll 由独立健康许可续期；主策略失联/私有流失效时不能仍由孤立 timer 永久续期。其作用是取消普通挂单，不关闭仓位，不自动证明 Algo 订单也被处理。[S10]

进程看门狗只在取得独占控制并确认主执行者已停止后接管应急撤单；不启动第二个报价器。网络中断或交易所整体不可用没有软件保证的“零风险恢复”，必须在压力测试中计入残余暴露。

正常关机：停止新增 → 解析/撤销订单 → 按退出策略降低库存 → 验证普通/条件开放单及仓位 → 结算费用/资金费缺口 → durable seal。若有任何未决，写 unclean 标记并保持告警，不能报告“全部平仓”。

## 21. 限频、账户量化规则与调度

统一限流器同时管理 IP 权重、账户订单计数、连接消息限制和交易所量化指标；REST 与 WS 共享账户预算，不把切换通道当规避限流的方法。

当前计数以实际响应和规则更新；本地保留待请求/UNKNOWN 的可能计数。撤单、查询、减仓、listenKey 与 deadman 的所需额度从当前订单集合和故障恢复计划预留；不是固定“留下 10%”即完成设计。预留不足时先限制新单。

量化规则可能惩罚低成交率或高撤单行为，阈值从实际 apiTradingStatus 等读取。该成本/限制进入动作可行性与请求影子价值；不以“每秒允许多少请求”代替对账户行为的约束。

优先级为：私有成交/安全事实 → 序列与连接完整性 → 必要执行/对账 → 信念更新和决策 → 参数拟合、研究导出与展示。任何优先级都不能饿死 listenKey、deadman 或订单结果。

测量 CPU、socket 写、落盘、过滤和求解的尾延迟。热路径 deadline 由端到端预测有效期和压测推导；超时后弃用陈旧结果，不能继续发出建立在旧仓位上的动作。状态改变未必使所有缓存失效，依赖追踪可复用，但最终每个 intent 都重过当前安全内核。

## 22. Rust 实现边界与现有代码迁移

新实现采用两个新增 crate，不因模块多就拆成微服务：

    crates/binance-protocol/
      rest, public_ws, market_ws, private_ws, trade_ws
      auth, decimal_wire, schemas, capabilities, venue_errors
    crates/binance-mm/
      truth/{l2,own_orders,futures_ledger,versions}
      inference/{hawkes,observation_bridge,change_filter,queue,latency}
      transition/{joint_events,fill_ctmc,price,reference_simulator}
      economics/{wealth,funding,exit,continuation}
      control/{legal_domain,quantity_search,joint_mpc,scheduler}
      safety/{mandate,reachable_exposure,margin,tail,health}
      execution/{intent,fsm,router,reconcile,deadman}
      runtime/{reactor,rest_worker,journal_worker,model_worker,watchdog}
      research/{capture,replay,shadow,export}

一个进程负责交易，一组固定容量任务队列；单独监控进程只做故障检测/被授权的应急接管。研究拟合可在 Python 离线运行，输出不可变模型制品；生产不调用 Python 计算器。

确定性 L2 使用整数价位的有序价格层结构，优先标准 BTreeMap 与紧凑快照，按压测再优化；不带外部 order ID 的 L3 链表。数量、价格、费用使用 checked 固定小数，乘积用 i128，概率/优化用 f64；NaN、溢出、非合法离散结果全部拒绝。浮点结果不能直接格式化发送订单。

单 writer 持有所有可变事实、预留和命令状态。优化 worker 获得不可变版本化快照，只返回 Proposal，不访问网络；统计 worker 只返回 ModelArtifact。I/O 收到帧立即打接收时间，不等待模型处理。

Proposal 必须携带：依赖的 book/private/account/rules/model/mandate 版本，完整执行 DAG，所有前缀的资源预留，目标值及误差、失效条件。单 writer 在提交及实际发送前验证；陈旧但可重认证的动作重新审核，其余丢弃。

最小数据合同：

    ModelArtifact:
      observation_semantics, instrument/rule version, training cutoff
      parameters/posterior, mark laws, kernel bounds, calibration evidence
      supported domain, approximation budget, reference version, content hash

    Proposal:
      snapshot dependencies, commands + prerequisites, reservations
      value delta, tail/margin checks, numerical/search uncertainty
      examined quantity intervals, binding constraints, expiry conditions

    RecoveryEvidence:
      durable cursor, queries and private stream epochs
      order/trade/account reconciliation, remaining ambiguity, clean flag

### 22.1 迁移前组件审查（历史处置依据）

| 当前组件 | 迁移裁决 |
|---|---|
| engine-core/book.rs 的 Kraken L3/逐单结构 | 已移出活动项目，新增 Binance 价格层实现 |
| kraken-protocol | 已移出活动项目 |
| trading-app/transport.rs、runtime.rs | 提取已验证的连接/调度思想；逐条重新验证 Binance 心跳、签名、路由 |
| trading-app/journal.rs、recovery.rs | 复用封存/校验/lease 模式，新增 Futures schema 和 intent durable 水位 |
| trading-app/account.rs | Kraken spot 余额/费用语义不直接复用，新增期货账务 |
| joint_model.rs | 人工六事件、三状态、固定候选研究代码；仅作历史对照，不直接标注生产 Hawkes |
| research_sim / historical tests | 保留结果与限制；新参考模拟器加入 L2 观测聚合、期货、未知请求与交付时延 |
| 本文新增模块 | 均待实现；文档完成不等于程序已具备能力 |

### 22.2 事件循环

    on_received(frame):
      assign_local_sequence_and_timestamps(frame)
      enqueue_raw_record(frame)
      event = protocol.validate(frame)
      truth.atomic_apply(event)
      execution.merge_ids_fills_and_pending_results(event)
      safety.refresh_exact_constraints_and_reachable_sets()
      inference.update_available_evidence(event)
      if hard_state_invalid:
        execution.issue_allowed_cancel_reconcile_reduce()
      else:
        scheduler.request_or_reuse_joint_optimization(snapshot())

    on_proposal(proposal):
      validate_snapshot_dependencies_and_plan_prefixes()
      reserve_account_resources_atomically()
      persist_required_input_watermark_and_intent()

    on_durable_ack(intent):
      revalidate_current_facts_filters_limits_and_ownership()
      send_through_serialized_command_manager_or_abort_unsent_intent()

    on_timer:
      process_protocol_heartbeats_leases_deadlines_and_right_censoring()
      service_due_reconciliation_and_funding_events()
      reassess_safe_incumbent_and_computation_deadline()

本地 abort 只对确定未发送的 intent 释放预留；send 中断、部分 socket 写和进程崩溃都可能要求按 UNKNOWN 恢复。

## 23. 旧模型的完整去向

| 模型/组件 | 最终处置 | 为什么 |
|---|---|---|
| Queue-Reactive Marked Hawkes | 核心保留，低维受约束，多尺度由数据选择 | 聚集性与数量尾部直接影响被动成交和逆向选择 |
| 公开 L3 个体队列/他人订单寿命 | 从 Binance 生产移除；仅在项目外归档历史代码 | L2 无对应身份，不能伪装已观测 |
| 自有订单生存/撤单竞态 | 核心保留 | 自身发送/回报可观测且影响实际风险 |
| 贝叶斯 L2 Queue Filter | 核心保留，联合且自适应支持 | 不可见排队位置必须用不确定性表达 |
| Fill CTMC/uniformization | 核心局部数值后端 | 计算首达/部分成交；避免错误的全市场 CTMC 假设 |
| Conditional Markout | 核心条件分布和验证任务 | 成交条件下价格变化不可忽略，不能独立加扣收益 |
| Latency kernel | 核心保留 | 发出动作与实际生效之间的市场风险 |
| BOCPD/隐藏状态 | 核心联合过滤职责保留 | 短记忆不足以解释结构变化；不能等同人工 regime 倍率 |
| 独立 Regime/IMM 打分层 | 不进入控制路径 | 同一证据重复计算和手工倍率会破坏一致性 |
| Inventory value/Continuation | 核心保留 | 防止短时域把未平仓风险藏到终点之后 |
| POMDP | 保留问题语义，使用近似求解 | 部分可观测不会因改名 MPC 消失；不做高维精确全局解 |
| Joint Stochastic MPC | 核心保留，增量/整数/随时可停 | 同时处理多单、部分成交、资金与执行序列 |
| A–S reservation price / 固定 gamma | 仅基线 | 不作为最终报价公式；其统计假设和风险偏好须明确 |
| Microprice/OFI/imbalance/波动 | 条件特征、基线和诊断 | 不当真实价格、不当固定报价倍率 |
| 神经点过程/MDQR | 保留研究挑战者，不是已否定或已通过 | 只有新增预测与净价值覆盖复杂度/尾延迟才替换条件模块 |
| 被动 propagator/行为冲击 | 研究与适用域诊断 | 小单通常无需全市场因果模型，但薄盘口/改善最优价可能例外 |
| 主动退出冲击 | 核心保留 | 几千美元也可能遇到深度缺口，实际滑点必须计入 |
| 跨资产库存转换图 | 本版范围外 | 单合约净仓位不需要机构资金网络 |
| 激励/返佣 compiler | 简化为已生效合同的现金流 | 不预支尚未获批的 Maker 激励 |
| 期货保证金/资金费/ADL | 核心新增/强化 | 不能继承现货会计与风险语义 |
| 经验历史场景 | 校准、压力测试、挑战者 | 不能替代动作条件联合转移，更不能把历史路径直接当反事实真相 |

采用一个核心组件不意味着已经证明它有净收益；上线仍需校准和经济证据。反之，证据不足首先意味着暂不允许该策略扩大真实风险，不等于随意从用户要求的目标架构删掉该模型。

## 24. 数据学习、选择偏差与规模验证

原始数据、训练数据、模型制品、规则/费用版本和回放代码均记录 hash。训练按时间切分，特征使用当时可获得数据；跨标签窗口进行隔离，包含相同市场冲击的重叠样本不能当完全独立。

Hawkes 检查条件计数/标记校准、时间残差、数量尾部和不同时段；队列检查首次成交、部分成交量与撤单竞态；Markout 按方向、排队、规模、延迟条件校准；延迟检查删失和尾部覆盖；组合模型检查联合库存与尾损。

只看 NLL 不能通过交易验收，NLL 变差也不应由“模型更高级”掩盖。参数后验很窄不证明结构误差小，数值 Monte Carlo 标准误不包含模型偏差。

公开回放无法知道虚拟订单真实排位；shadow 只能验证数据、延迟、意图和预测，不证明实际成交和收益。测试网只证明其支持的协议行为，不能拿测试网深度/成交来拟合主网收益。

规模放大需要真实自有成交证据。小规模数据不足以支持全部可行大规模；将订单规模、队列和行情支持域写入制品。用低额订单得到低风险不能证明大额容量，也不能永久拿“小资金”作为只挂最低量的理由。

存在主动收集数据的必要时，试验作为受独立 ExperimentLossBudget 约束的信息获取任务：在事前列明要辨认的参数、合法动作区间、停止规则和最大试验成本后选择规模。允许在支持域边界逐步探索，但不能一边以最小单收数据、一边宣称已覆盖全账户容量。

随机化/重叠支持用于比较动作，不要求用强化学习策略。撤单导致的信息性删失、只有已选订单才有 fill 标签和选择最大估计收益的偏差，都在报告中说明；不存在支持重叠时，不能靠逆概率加权凭空补出反事实。

## 25. 验收：收益、利用率与故障同时通过

### 25.1 基础正确性

* 与官方序列规则一致的 L2 bootstrap/resync；整消息原子性；乱序、重复、缺口、未知深度。
* tick/lot/fee/funding 精确运算；成交、账户、收入和期货成本基准对账。
* 随机打乱不同流交付，重复 TRADE_LITE/完整事件；结果无重复数量或重复费用。
* 新单/撤单/改单在 durable 前后、socket 写中、ACK 前后分别崩溃；重启无失管预留。
* 不把 confirmed qty、pending qty、amend 互斥状态相加出伪造敞口，也不漏掉 cancel+new 的双重风险。
* 任一计划前缀都满足约束，所有失败分支可恢复，规则变化后旧 proposal 不能直接发送。
* 序列溢出、磁盘满、CPU 超时、时钟漂移、listenKey 失效、交易所 503/429/418、私有/公开单独断线均有故障注入。

“零幽灵订单”验收指每个异常订单都被识别、保留风险、进入有证据的恢复状态；不声称外部交易所永远不会产生未知状态。故障测试通过也不是证明所有故障都被穷尽。

### 25.2 数学和求解正确性

* 小有限模型穷举与求解器一致；故意非凹价值不能只返回初始局部峰。
* CTMC 行和、非负性、质量守恒、吸收/部分成交，uniformization 尾界与高精度参考一致。
* Hawkes 核量纲/归一化、受约束核稳定性、观测聚合下推断偏差。
* 同一市场冲击共同影响多单，禁止把边际成交独立化；收益会计不重复计 Markout/退出费。
* 时间外重放无未来信息；暖机与参数切换不混用不同核记忆。
* 近似支持扩展/合并、H 改变和搜索预算改变时记录动作与价值敏感度。

### 25.3 经济验收

同样账户资本、费用、风险委托、延迟、退出和运维口径下，比较：

    合法简单 Maker 基线
    + QR
    + Hawkes
    + 联合队列与 Fill/Markout
    + 变点/延迟条件化
    + 联合续值和动态整数数量

组件之间有交互，单项消融不能说明全部因果归属；增加联合消融和跨时段复验。真实净损益扣除未平库存退出估值、费用、资金费、试验损失及运行成本；不能只报已平仓赢单而把亏损库存留在账外。

记录时间外置信区间、块相关性、选择偏差和尾部；所需有效样本量由决策精度和损失容忍确定，不固定“跑 3 小时/成交 100 笔就盈利”。没有统计证据时写证据不足。

每笔决策必须输出：

    selected_notional / legal target lots / action path
    expected net USDC / fill-quantity distribution / conditional exit value
    incremental value of next lot
    binding constraints: fee, margin, tail, queue, latency, support, API, compute
    remaining useful capacity / capital opportunity estimate
    searched intervals / unsearched intervals / search gap status
    model/parameter/numerical uncertainty separately

每个评估窗口报告账户净 USDC/小时、资本收益、单边总成交名义、周转、资本/保证金利用率、净库存、主动退出比例和闲置原因。以“风险很小”不能代替收益验收。也不设必须挂到权益某比例的考核，让系统为了好看而做负收益交易。

“Edge × 周转”必须注明分母：若每往返 1,000 名义净赚 0.5 bps，收益为 0.05 USDC；若使用买卖两侧总成交额 2,000 作分母，则对应 0.25 bps。4 bps × 1,000=0.40 只是费用算术例子，不代表该账户当前费率。

## 26. 实施顺序与上线边界

| 阶段 | 交付 | 进入下一阶段的证据 |
|---|---|---|
| B0 协议合同 | CapabilityManifest、schema/错误 fixtures、RiskMandate schema、精确单位 | 所用端点逐项覆盖，未知关键字段/错误不能默认放行 |
| B1 事实与采集 | Binance L2、参考流、原始日志、确定性回放 | 序列/缺口/时钟/coverage/落盘恢复验证 |
| B2 私有与账务 | 自有订单、TRADE_LITE 合并、期货资金/费用、规则更新 | 交易/账户/收入对账和故障注入 |
| B3 执行和安全 | FSM、预留、原生改单、减仓、限频、deadman、恢复 | 端到端未知结果与所有计划前缀检验 |
| B4 联合概率模型 | Hawkes、观测桥、队列、CTMC、价格、延迟、变点 | 联合校准、参考误差、支持域和版本热切换 |
| B5 控制与继续价值 | 全合法数量域搜索、组合动作、尾值、解释日志 | 小模型参考解、非凹搜索、容量与超时行为 |
| B6 主网证据 | 获准只读、shadow、授权试验、规模支持与经济比较 | 真实执行与净收益证据，不继承 Kraken 实验结论 |

这些阶段是工程依赖，不是资金档位。部署资金、保证金和试验量按同一可行域与风险委托计算，不恢复 10%/25%/50%/100% 的人为放大阶梯。

当前可以开始 B0–B3 和离线模型研究；没有真实费率、网络测量、账户规则、风险委托和主网执行证据，就不能声称生产参数已经确定。最终确定的是计算方法与责任边界，外部事实必须获取，偏好必须有来源。

## 27. 官方文档审查范围与完成度

本轮查阅的是本系统涉及的 USDⓈ-M 行情、账户、普通/条件订单边界、WS、错误/限流说明及 changelog；不是 Binance 全产品、所有语言版本和未来变化的穷尽审计。个别旧 URL 已不可达，不把打开文档首页算成核验端点。

三个独立状态：

    D：官方说明已阅读，已记录设计约束
    I：协议实现及 fixtures/故障测试通过
    A：该账户、该标的、该环境实测通过

本轮达到相关条目的 D；I/A 尚未完成。用户数据页面部分 schema 以动态加载呈现；完整字段、枚举和兼容规则仍需在 B0 下载 schema 并用真实样本核验。链接数量不等于覆盖率。

| 审查项 | 本轮发现/明确 | 未完成的落地验证 |
|---|---|---|
| 修改订单 | 重排队、总量、GTX/部分成交边界、reduceOnly 不改属性 | WS/REST 两种路径和竞争分支 fixtures |
| 修改关联 | modifyId 不保证唯一；AMENDMENT 的关联字段 | 重复/缺失/延迟响应关联 |
| 收入补数 | income 不再用 page | 高密度同毫秒记录、导出回补和账务一致性 |
| 产品杠杆 | 最大档位按 symbol/account 查询，非固定 125 | 当前 USDC 合约实际限制 |
| Public/Market/Private | 路由与生命周期分别管理 | 原生连接、心跳、轮换、重复和缺口 |
| RPI 与聚合 | 普通 depth 与普通成交口径区分 | 当前字段/缺字段版本的解析和训练标签 |
| ADL | symbol 风险与账户排位不同 | 实际账户响应和事件处理 |
| 费用与模式 | 示例费率/余额不可作为事实 | 实际佣金、费用资产、逐仓和 auto-add 状态 |
| 保证金 | 账户字段与档位共同校验 | 所有潜在成交前缀、实际订单占用 |
| 历史与权限 | 查询保留范围、产品权限必须入合同 | 账户可用端点、分页边界、真实对账 |

### 27.1 资料索引

以下文档按 2026-11-07 读取；实施和发布前再次核对版本。数学章节是本项目设计，不是声称 Binance 官方提供这些策略。

* [S01：USDⓈ-M Change Log][S01] — income、modifyId、产品杠杆等近期变化。
* [S02：Market Stream Connect][S02] — Public/Market/Private 路由。
* [S03：Local Order Book][S03] — U/u/pu 与快照对齐规则。
* [S04：Public Streams][S04] — depth、单标的/全市场 bookTicker、RPI 观察。
* [S05：Market Streams][S05] — aggTrade、q/nq、mark/funding 与合约事件。
* [S06：REST Market Data][S06] — filters、时间、funding、标的 ADL、产品范围。
* [S07：REST Account][S07] — 账户、费率、档位、模式和量化规则。
* [S08：WebSocket API General Info][S08] — 交易 WS 鉴权、连接与限流。
* [S09：User Data Streams][S09] — 私有事件、增量账户、listenKey 和顺序保证范围。
* [S10：REST Trade][S10] — 普通订单、修改、查询、减仓与自动撤单能力。
* [S11：STP FAQ][S11] — STP 的作用范围与 TIF/改单限制。
* [S12：Wu 等，Queue-reactive Hawkes][S12] — QR-Hawkes 原始研究。
* [S13：Adams–MacKay，BOCPD][S13] — run-length 变点过滤原始研究。
* [S14：General Info][S14] — 503 UNKNOWN、系统保护、HTTP 错误与限频。
* [S15：WebSocket Trade][S15] — 原生 order.place/modify/cancel/status。
* [S16：Spot WebSocket Streams][S16] — 稳定币参考流使用独立 Spot 协议。

[S01]: https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/change-log
[S02]: https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/websocket-market-streams/Connect
[S03]: https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/websocket-market-streams/How-to-manage-a-local-order-book-correctly
[S04]: https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-streams/public
[S05]: https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-streams/market
[S06]: https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/market-data
[S07]: https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/account
[S08]: https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/websocket-api-general-info
[S09]: https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/user-data-streams
[S10]: https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/trade
[S11]: https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/faq/stp-faq
[S12]: https://arxiv.org/abs/1901.08938
[S13]: https://arxiv.org/abs/0710.3742
[S14]: https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/general-info
[S15]: https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-api/trade
[S16]: https://developers.binance.com/en/docs/catalog/core-trading-spot-trading/api/ws-streams/~

### 27.2 审查来源与保留证据

外部 256 行规范：BINANCE_USDC_MM_CANONICAL_V1.md，SHA-256：

    55f8754a1ae3c001bbbed7c3d7ddd899f82f6f89bf954f327a2d154798df770d

附带《最终架构决议》：SHA-256：

    065e6180137201a09341270b1f1b9bdabef5394f2d00ca26961137333d6eba61

上述材料已逐节对照，原附件未修改。原 Kraken 历史设计及上一固定档位版已有外部备份；设计审查轮只更新了规范与说明；后续实施进度见 IMPLEMENTATION_STATUS。历史测试和失败结果保留，不因架构修订改写为通过。

### 条件撤单标记合同（2026-11-08 实施补充）

撤单标记分布按当前各 offset 的可撤外部量作条件归一化。设原标记 law 为 p(q,o)，物理支持为 q<=E(o)，则合法撤单使用 p(q,o)/Z(D)，Z 为合法质量之和；Z=0 时该撤单通道强度为零，不产生 Hawkes 激励。有限 bin 与几何尾部的支持质量分别解析计算，不把超量标记截成队列总量。机械层对不存在价位或超量撤单返回错误。

无事件暴露积分与事件项必须使用同一支持域。ExactEvent 新增 mark_context_after；EventWindow 新增 initial_mark_context。包含撤单通道的潜在路径训练必须提供这些状态上下文，否则拒绝计算；不含撤单通道的既有输入可继续使用默认无界标记。公开 L2/aggTrade 仍须使用观测桥，不能直接伪装成潜在路径。旧无条件撤单参数必须重新拟合和校准后才可使用。

CTMC 的 build_from_model 固定 Hawkes 连续记忆，按每个离散状态重新计算 QR 基准和标记条件分布。数值数量域以 quantity_caps 显式给出，域外概率进入独立吸收状态，不通过重新归一化删除。该有限局部后端不等同于完整非平稳 Hawkes 系统的精确指数解。

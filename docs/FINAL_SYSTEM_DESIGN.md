# Binance USDC 永续做市系统：统一内核设计规范

更新于 2026-11-14（双 crate / 双模式精简版本）。本文规定目标行为与验收条件；当前代码实现状态另见[实施状态](IMPLEMENTATION_STATUS.md)。

本文是活动项目唯一的架构、数学、风险、经济计量和交付规范，整体替代此前内容，不再采用“后续补充章节覆盖旧章节”的规则。实现进度及复核范围见[实施状态](IMPLEMENTATION_STATUS.md)。

## 1. 决策摘要、边界与证据等级

**本规范要求一次性交付完整目标系统，不接受“第一版/第二版”分期功能、固定报价替代、参数永远冻结或单手产品限制充当完成标准。** 既有工作 Issue 可以由不同负责人并行执行，但没有可独立宣称合格的降级产品。真实实现进度与可执行命令分别见 [IMPLEMENTATION_STATUS.md](IMPLEMENTATION_STATUS.md)、[OPERATIONS.md](OPERATIONS.md)，文档不声称现有代码已完成。

**唯一数学定义**：在真实信息与行动权限下，采用部分可观测、动作依赖、能够持续学习的 **Bayes-adaptive event-time semi-Markov control**，在跨时段资本、尾损、订单可达敞口和学习授权约束下，**只最大化期望可清算账户净财富**。成交量、Fill Rate、Markout、Maker 占比、请求速度属于诊断/KPI，不是第二个价值函数。HJB–QVI 是该 Bellman 问题在适定条件下的连续时间表示，不是另一套策略。

唯一生产链：

```text
Binance 实际公共多档盘口/成交/mark/index/funding + 经许可的私有订单/账户/费用
 -> 带本机可得时间、来源与缺口的完整 Canonical Facts、订单、风险/WAL
 -> 已观察状态 X + 隐藏执行 Z 与未知规律 Θ 的联合后验 b(Z,Θ)
 -> 动作条件联合市场—执行—价格—账户—观察核 K
    QR-Marked Hawkes（保留的市场模型）+ 必要的执行生存/局部 Bayesian 状态
 -> 单一净财富 Semi-Markov Bellman/QVI：联合价格、数量、层数、Keep/Cancel/Amend、主动减仓和复核
 -> Shadow: 硬无发送候选/ModelUnavailable；Real: 授权、真实 WAL 与真实下单
 -> 真实成交/未成交/部分成交/CancelPending/费用/未来价格与净财富
 -> 对同一 K 的 sequential likelihood/Bayesian 学习、预测校准和完整价值重建
 -> 原子发布一致的模型+联合后验+继续价值；未来决策使用新版本
```

**硬边界：**
1. 两个 Rust crate：`mm-core`（唯一状态、统计/学习、QVI、账务、风控、FSM、WAL）、`exchange-connectors`（Binance 真实 API/WS/账户、发送、部署与独立保护）。只有 Shadow Run 与 Real Run 两种模式；`mm-sim`、Replay/Paper/虚拟 Fill/PnL、第二策略/独立模型平台、CI 不在最终目标。
2. 完整保留真实可获得的多档 L2、事件、订单和账户因果历史。固定八维特征不得阻断子模型所需信息；同时不可伪称 Binance L2 为原始 L3。特定子模型只允许使用可证明充分或经前瞻预测损失界检验的状态压缩。
3. Hawkes 保留、统计资格必须由真实预测验证；Bayesian 的隐藏状态数不是硬性准入数字。执行状态 Z 和未知参数 Θ 用**联合**后验更新，不得把同一真实证据独立计两次。
4. Real 允许基于真实订单结果受控持续统计学习，**非热路径**估计新参数、再构建/验证继续价值和误差后原子发布；热路径只做因果状态/后验与有界经济决策，不运行无界训练或独立策略竞赛。
5. 无已校准支持/风险/数值资格的普通新增风险订单不能发送，缺失报告 `ModelUnavailable/Unsupported`；破除冷启动的真实学习订单需要用户**独立明确**批准资金、损失、敞口及可识别范围，不冒充已经证实盈利。
6. 真实费用、Funding、库存处置、延期成交及账户现金仅计一次。交易所 dead-man、独立 watchdog、CancelAll、WAL/UNKNOWN 和核账不可删除；交易所不可达不得报告物理零残单。
7. Rolling Debug 默认 60 秒；真实执行 WAL、长期学习证据、事故归档独立持久化。Linux 不可变构建，目标主机人工真实验收，不新增 CI/回测/模拟平台。

### 1.1 两个 crate 的责任

| 唯一模块 | 职责 | 禁止 |
|---|---|---|
| `mm-core` | 精确单位、事实状态、订单簿、QR-Hawkes、联合信念、有限 QVI、动态多层订单、库存、账务、WAL、风险、订单 FSM、状态恢复、模型准入、内部阶段耗时 | Binance 网络访问、第二套经济策略、虚构成交、自动资金授权 |
| `exchange-connectors` | Binance API/签名/订阅/端点、REST/私有与 WS、原始收包时间、真实规则和账户刷新、发送、计时、服务/部署、保护性 watchdog、运行报告 | 决定经济最优报价、替代 Core 账本、在 Shadow 发送、私自放宽风险 |

正常一个做市主进程；真实资金无人值守时可增加一个**仅有撤单、核账、经授权减险权限**的独立 watchdog，不构成第三个 crate 或第三种策略。Connector 子命令可以提供只读 status/控制与人工运维，但不建立另一种市场运行模式。

### 1.2 两种运行模式

| 模式 | 真实输入 | 决策 | 网络交易权限 | 可声称的证据 |
|---|---|---|---|---|
| **Shadow Run** | Binance 实时公开市场证据；有合法只读权限时可读取账户事实 | 同一 Core 的预热、模型准入、实际 QVI 候选和诊断；无合格模型报告 `ModelUnavailable` | **代码与部署能力双重硬禁用** | 数据、预测、数值耗时与理论动作；**不是**自有成交或 PnL |
| **Real Run** | 实时公开、真实私有、账户/REST；启动恢复 | 同一 Core 的真实风险/账务/QVI/TTL/动作准入 | 用户显式批准账户、市场、资金、权限、风险委托、退出方案后放开 | 已观察订单、生效证据、真实成交/费用、仓位、净财富与残余风险 |

Shadow 的 Proposal 仅是候选：不可写成 `Sent/Pending/Fill`，不可合成资金、队列、成交或收益。Recorder 只采集真实公开消息，尚未完成模型判断，不得包装成完整 Decision Shadow。Real 下单必须重新检查最新事实、额度、费用、模型、时钟、保护和持久水位；Shadow 通过不会自动授权 Real。

### 1.3 证据与安全表述

数学证明证明假设成立下的方程及界；Binance 数据检验统计识别与时钟；真实账户检验自身成交和费用；运行检查验证所覆盖的协议、实现及风险行为。这些证据不可互相替代。没有真实账户样本就不能声称可盈利、已校准自有队列或能保证零残单。性能目标不是实测值；交易所取消倒计时不是同步撤销确认。

### 1.4 支持的产品、真实权限与数值完整性

生产实例为经账户/地区/交易规则核实的 Binance USDⓈ-M USDC 线性永续、独立单账户单交易对；不同符号的 Shadow 观察必须各自保留来源/样本域，不代表跨符号共享隐藏队列或真实账户证据。One-way / Single-Asset / Isolated 和账户实际 Maker=0 均须查询确认；未知或不符禁止新增风险；实际 Funding、Taker、退出、冲击、USDC 基差及运营成本另计。

目前报告在东京服务器运行的 UNIUSDC、AAVEUSDC、BNBUSDC Shadow 是候选真实市场**公开观察**来源，不是自身订单执行、费用、收益或完整模型的资格证明。品种可交易与否由实际 tick/lot/最小名义、资金与模型动作域确定；当前代码每侧一槽、四手 SOLUSDC 的 6561 模式超过 4096 上限是**必须修复的执行目录/求解表示瓶颈**，不能通过把最终产品缩成“仅选 1 手就达到 5 USDC 名义”的交易对逃避。完整合法多档、多量、部分成交/在途风险必须受支持，允许有证明的因子化或稀疏表示，不能丢失实际需要的联合依赖。

## 2. Binance 产品、权威数据与动态配置合同

**Exchange-Sourced-Truth Rule：只要 Binance 提供能够核验的当前事实，就从其官方适用端点获取；禁止把 API 文档示例、历史宣传、测试 fixture 或隐式默认值写成生产动态常数。** 启动必须从 API 构建 `ExchangeFacts`，运行中按流、变更信号和各事实的有效期刷新。刷新失败时分类失效与拒绝受影响的新增动作；不在每次微秒级 QVI 决策同步发 REST。

### 2.1 来源清单及使用频率

| 事实/可观测变量 | Binance USDⓈ-M 来源或能力 | 新鲜度/失败原则 |
|---|---|---|
| 产品状态、币种/结算、乘数与过滤器（tick、step、notional、订单上限、可用 TIF）、公共请求窗口 | `GET /fapi/v1/exchangeInfo` 与当前适用的官方规格 | 启动加载、规则变化重读；过期禁止受影响新单 |
| 实际 Maker/Taker/RPI 手续费 | `GET /fapi/v1/commissionRate` 等本账户适用查询；逐笔实际手续费在私有成交/账单确认 | 启动与生效范围刷新；无法证实零 Maker 则无新增风险 |
| 仓位模式、杠杆、保证金配置、逐仓资产、余额、风险及杠杆档位 | 经授权的 Account / Symbol Config / Position / Leverage Bracket REST 及私有事件 | 启动重叠核账、事件驱动更新、缺口强制重查 |
| 真实活动订单、改单/条件订单、实际成交、Funding/Income | Open Orders / Order / User Trades / Income / Algo 适用接口及用户数据流 | 订单状态不能靠公共盘口推断，停机与重启必须核验所有适用订单类型 |
| 本地 L2、BBO、聚合主动交易量和方向 | Depth WS + REST Snapshot / BookTicker / `aggTrade` | 原始时钟、序列、覆盖；订单簿缺口后重建 |
| Mark、Index、Reference、资金费率/时间、溢价 | Mark Price WS、Premium Index、Funding REST 与结算账单 | 预测与已结算严格分离；强平基准不以 mid 替代 |
| 可用的 OI、历史 Taker Buy/Sell、交易安排等低频信息 | 官方 Market Data / Trading Schedule 接口（仅实际提供、许可且有识别价值时） | 不假设其频率等于高频订单流，不强制每类信号都进入 QVI |
| IP/账户请求限制、订单计数、量化规则及响应消耗 | Exchange Info、接口权重文档、返回头和账户指标/错误 | 分维度实时预算，撤单/对账/deadman 资源预留由实际工作量与风险约束决定 |
| 服务器时间与连接可用性 | Server Time、实际 WS/REST 接入及本地主机单调时钟 | 校准偏差及不确定区间；不会由时间戳反推出未知撮合时刻 |

该清单是**获取合同**而非宣称全部字段已在代码中接通。具体方法、签名、请求权重、账户版本与适用地区需按最新 Binance 文档和实际响应验证。[B1–B4]

### 2.2 数据分级、有效性与权威冲突

`SourceFact` 至少包含 `source, venue, environment, account/symbol, request_or_stream, connection_epoch, receive_monotonic, exchange_time_semantics, version, observed_at, valid_until, completeness, confidence, raw_evidence_id`。未提供时间或有效期时明确 `Unknown`，不能从旧缓存伪装当前真值。

- **Exchange facts**：权威规则、实际账户费率、余额、成交、限额、产品状态。适用的私有更新与 REST 重叠对账；冲突锁定受影响交易，不选择对自己更有利的数字。
- **Observable market facts**：带真实覆盖/交付语义的公共 L2、trade、mark、reference、Funding。WS 增量及时使用，必要 snapshot 重新同步；不从净深度变化伪造 L3 撤单/新增标签。
- **Estimated latent state**：自有队列位置、生效时间、未来 fill、动作条件价格和尾部，仅可在模型中形成后验与误差界，**不是 API 事实**。
- **Mandate/configuration**：资本授权、保护资产、尾损预算、会话截止、运行区域、签名权限、CPU/磁盘限额和无损数值容差是用户与实现约束，不能“从交易所推导”。
- **Frozen model parameters**：Hawkes/观测/执行估计值与继续价值由合格数据及预热发布链产生，有版本/支持域/失效条件；不是 Binance 直接返回的事实，也不允许无根据硬编码。

按来源需要配置刷新策略，不能任意设置“每 30 秒查询手续费”来代替到期合同。行情高频流使用异步接收，慢规则/账户查询在启动与必要时刷新。必要事实缺失、超时、资格不符或地理/权限拒绝时保持无新增风险；不尝试绕过交易所限制。

### 2.3 交易动作与账户能力

Maker 订单采用当前合约证实支持的 post-only 语义（例如 Binance LIMIT+GTX）；所有 tick/lot、价格区间、数量、账户限制、STP、改单及 reduceOnly 能力逐项检查。GTD 若依当前规则至少需要未来 600 秒，则**不得**充当毫秒级 TTL 的保护：短寿命通过独立定时器、主动 Cancel/Amend 和交易所撤单事实控制。Client 本地期望寿命与真实交易所最后存活时刻分别记录。

动作集合为 `Keep/Post/Cancel/Amend/Replace/Wait`，以及经核实可执行的保护性 `reduceOnly IOC/MARKET`；不同动作是否可用由当前能力、规则、请求额度和风险状态决定。杠杆仅改变资源，不创造额外净优势。订单数量/层数不使用固定倍数扩张；有限计算域必须记录未覆盖的动作与价值误差。

### 2.4 请求预算和安全余量

REST、WebSocket、订单计数、账户量化限制按真正共享范围分别追踪。未知发送按可能消耗预算；HTTP 成功不等于撮合/撤单生效。应急 Cancel All、订单查询、私有续期、独立 watchdog、reduceOnly 与 deadman 必须先取得实际计算出的保护余量。普通报价不得占用这些预留。新的 Binance 规则变动导致相应能力/请求预算失效并锁定新风险。

## 3. 信息状态、时钟和单位

### 3.1 可观察事实、隐藏真实执行与未知模型参数的联合信念

第 n 个实际本地可决策时刻定义 `S_n=(t_n,X_n,b_n)`，`b_n(dz,dθ)=P(Z_n∈dz,Θ_n∈dθ | \mathcal F_n^{obs})`。`\mathcal F_n^{obs}` **只包含本地此前真实收到的公共/私有/账户消息与己方已发送动作**；`X_n` 是其已知的完整可得多档盘口、成交、价格与时间/事件历史、全部自己订单/在途请求、已确认账户、风险/学习预算与合法资源。`Z_n` 是尚未观察的物理真实执行/队列/未通知 Fill、订单实际生效及中间风险；`Θ_n` 是市场到达、成交/价格响应、延迟、漂移与观察机制等未知规律。

真实账户可能已经因未通知成交改变；本地 `X` 的变化 `X'=F(X,a,\tau,o)` 只能写入**已收到消息或已发送指令**所确定的事实，不能暗中得知 `Z`。所有未决订单按可能共同成交的可达风险集锁定。`Z` 和 `Θ` 必须用同一个观察 likelihood 条件更新；有限参数假设或稀疏分解只是计算近似，不准未经证据断言独立、给相同信息重复计数、或把它们全部乘进订单物理 FSM 目录。

状态压缩的标准是“对全部合法动作下未来可见观察、净财富、路径风险和学习后验**决策充分**”，而不是预设八维盘口、两个隐藏状态或完整原始字节都进入每个数值函数。共同事实层不可无理由丢信息；子模型可采用数学上充分或经统计/动作差误差核验的因果特征。

### 3.2 因果时钟与精确单位

每条输入保存 run_id/source、connection/book epoch、本地序号、receive monotonic/wall、交易所 E 与按类型解释的 T、源身份、原始 payload/schema。mark 消息中的 T 若为 nextFundingTime，不能解释为成交时刻。跨流 E/T 不构造撮合全序；晚到补数不回填历史策略输入。

报价用规则 tick/stepSize，原始行情/费用用显式 decimal atoms/scale；pricePrecision/quantityPrecision 不能替代下单过滤器。金额、数量、价格与收益误差均有单位，溢出、NaN、无穷和不整除显式失败。

账户现金、保证金、已实现盈亏与经济等价现金分开。参考 USDT 永续换算：若 S 为 USDCUSDT（USDT/USDC），P_ref_USDC=P_base_USDT/S；同时记录基差、USDC 脱锚与异步误差。mid、official mark、index、reference 不混为同一价格。

### 3.3 Observable Belief-State Contract（观测信念状态合同）

在真实增广过程受控 Markov、观测机制因果且包含交付队列/年龄、先验及模型给定、策略仅适应 F^local 时，完整条件分布是控制的充分信息状态。[R5] 这不证明有限粒子、少数矩或任何当前代码字段充分。静态未知参数也须进入后验；压缩/估计误差另行计量。

合同输入为当前已知 z、联合 b、剩余资源和合法动作；输出为等待时间、实际收到的观测、下一已知状态与后验以及积分后的经济奖励联合 law。未观测的真实库存/队列/生效状态只在条件积分和抽象数学论证中作为隐变量，不能注入在线已知状态。模型中的真实成交收益不是本机已知收益；不得用尚未收到的成交、强平或隐含奖励更新在线后验。无通知的生存似然也必须更新，且考虑通知可能仍在途中。

有限状态充分性的证据分两类：模型内可证明的受控 lumpability/滤波闭合；真实数据上额外可得历史对下一观测、奖励、风险和动作差值的时间外预测检验。检出增益可否定当前压缩；未检出增益只是在检验功效/支持域内未拒绝，不能宣布数学充分性。所有策略比较使用同一可得信息，不用隐藏状态最优解作为可实现基准。

## 4. 目标、财富和非二次库存价值

### 4.1 唯一账务恒等式

线性合约用自融资等价现金 c：买入 f@p 时 c'=c-pf-fee、q'=q+f；卖出时 c'=c+pf-fee、q'=q-f。Funding/其他现金仅按其经济事件记一次；常见线性合约符号为 -q×结算名义价格×费率，最终以实际结算规则及账单为准，预测费率和已结算资金不重复扣除。W_mark=c+qm，其中本设计 m 明确取 official mark，不等于期货钱包。

单次成交方向 sigma∈{+1,-1}：

```text
ΔW = q Δm + sigma f (m' - p) - fee
ΔV = ΔW + u(t,S') - u(t,S)
```

同一观测区间多笔成交的精确端点核对：

```text
ΔW = q_start (m_end-m_start)
     + Σ sigma_j f_j (m_end-p_j) - Σ fee_j + other_cashflows
```

成交、价格、费用和库存必须由同一条路径产生。端点恒等式不替代中间保证金/清算/竞态路径。markout 是诊断，不再作为独立毒性成本扣一次。用标记价格计入的库存变化不能另加所谓 alpha 收益。

结算重置成本基准时调整等价现金，避免重复实现盈亏；真实账本按交易所语义对账。收入、成交、ACCOUNT_UPDATE 不是三份可直接相加的现金流。

### 4.2 唯一净财富目标、经济期限与真实终端

令 T 是有明确用户授权与处置/继续经营合同的经济评价终点，`W_T^{liq}` 是包含期末实际库存、未决命令和仍可能发生但未通知成交的**条件可清算净账户财富**；`C^{op}` 只含尚未记入账户权益且与策略相关的实际运营成本。唯一原始目标：
\[
\boxed{\pi^*\in\arg\max_{\pi\in\Pi_{\rm adm}}E^\pi[W_T^{liq}-W_0^{liq}-C_{0:T}^{op}\mid\mathcal F_0^{obs}].}
\]
**删除原“期望净财富≥0 之后最大化成交量”目标。** 没有独立 `Q_V`、固定二次库存惩罚或额外成交奖励；真实成交量仅为 KPI。真实费用/已实现盈亏/Funding/估值按 §4.1 自融资账户恒等式且只计一次。

终端 `V(T,S)=E_b[W_T^{liq}\mid S,\text{declared exit/continuation policy}]` 包含所有适用普通/条件订单撤销与核验、未知执行、库存逐档可执行退出、实际费用、滑点、Funding、强平/ADL、退出失败和交易所不可达分支。已观察账户事实不能把隐藏潜在成交伪装为已知现金；未解决状态不填零。全部动作使用**同一 T 和退出规则**。允许跨窗口继续经营时，必须具体声明合法未来资本、风险和知识继承的条件继续价值；不能把亏损库存挪出会话盈利口径。期望净财富下的库存边际价值来自整组订单共同继续价值而不是独立库存控制器。

### 4.3 风险委托、学习授权与时间一致性

`RiskMandate` 明确实际资本、保护资产、可达敞口/保证金/库存、订单及资金权限、最大损失/尾部容忍、学习实验资金与损失额度、交易时段、评估终端及退出要求；不能从账户余额自动推导风险偏好。

硬交易规则、最坏可达同时成交仓位、保证金和真实权限直接成为可行动作约束；路径损失概率/Expected Shortfall/首次越界/学习损失预算必须在联合核中保留风险历史及剩余额度，不能每次复核重置为满额度。静态 CVaR 或终点亏损概率不自动具有时间一致的 Bellman 递推，须使用风险状态增广、约束动态规划或条件成立的对偶/占用测度法，分别报告数值、统计与风险支持外误差。模型未知时不得把尾部风险当零。

真实冷启动识别单只有**单独事先授权**、有可信真实资金/损失/敞口边界时才可发，不必伪称其即时经济优势已验证；没有预算或可靠界，Real 不为学习发新风险单。探索预算及已用额度计入状态，不得跨时间重复借用。

### 4.4 Mark–Book–Executable Wealth Contract

三种计量必须由同一条路径关联：W_mark=c+q m_mark，W_book=c+q m_book，W_close=c+X_close(q,D)。因此 W_book−W_mark=q(m_book−m_mark)，W_close−W_mark=X_close−q m_mark。换估值基准不创造收益：同一完整状态下 u_book=u_mark+q(m_mark−m_book)；在信念状态下取该差值的条件期望。退出不确定时 X_close 是声明退出策略的随机净现金，不是可见深度的无条件兑现承诺。

联合模型需刻画 official mark、book、index/reference 及其基差与延迟，不能用 book mid 代替强平基准。实际保证金使用钱包、成本基准、逐仓资金和交易所档位规则；经济等价现金 c 不直接代入交易所保证金公式。财富端点可对账，不足以判断路径上是否曾强平；路径风险合同见 6.5。

## 5. 联合市场模型：观测尺度 Queue-Reactive Marked Hawkes

### 5.1 保留 QR-Marked Hawkes，统一观察定义和参数单位

**保留** Queue-Reactive Marked Hawkes 作为当前生产市场事件模型，使用真实可得多档形状、事件时间/批次、交付年龄、成交流和必要历史条件，输出联合市场事件/marks 的条件强度或批次概率，不直接输出报价与利润。Hawkes 统计资格由真实前瞻评分和动作决策价值证明，不由是否存在某个 `HawkesMark` 字段强制；候选更简洁的模型可以用于非热统计对照，但 Real 只有一个已审定联合核/控制器。

`joint/hawkes.rs` 使用**归一化指数核**，文档、拟合及 ModelRelease 必须严格采用同一单位：
\[
\lambda_e(t\mid\mathcal F_t^{obs})=\mu_e(X_{t-})+\sum_{j,k}A_{ejk}H_{jk}(t-),\quad
H_{jk}(t)=\sum_{t_\ell<t,j_\ell=j}\beta_k g_j(m_\ell)e^{-\beta_k(t-t_\ell)}.
\]
其中 `μ,H,λ` 单位 1/s；`A,g` 无量纲，`β` 单位 1/s。若使用不含 `β` 的旧记忆定义，必须对 `A` 换元，不能以不同量纲复用参数值；稳定/非爆炸覆盖整个支持域而不是某单点。

公开 L2 是可观察价位净变化的批次，不等于已识别 L3 add/cancel 原始事件。对连续事件与定期批次分别定义观测/生存 likelihood，不能把一批净变动拆出不存在的逐笔事件，也不能对批次重新乘 Hawkes 生存。价格、Fill、延迟、mark、资金的共同后果由 §5.4/§6 同一动作条件核给出，不用独立预测相乘造相关性。

### 5.2 支持、统计校准、持续学习和版本一致性

- 联合标记合法数量/价位、FIFO 与共享消耗、同一批次其他事件、价格/资金和路径风险须由同一核定义。合法标记的强度归一化、禁止非法深度和截断外丢质量等仍生效。
- **参数 Θ 在真实观察下可以持续学习**。快路径增量更新 Hawkes 记忆和局部执行/参数联合后验；非热路径继续估计、前瞻评价、漂移检测、构建新模型/继续价值和完整误差。不能用未来成熟标签改写历史决策，也不能同一价格/Fill 事实分别重复似然计数。
- 新模型与同一观察/参数后验 schema、动作支持域、风险与资金、QVI/continue value、数值/统计/结构/尾部误差作为一个不可变版本原子激活。旧 Proposal 失效；在模型+价值不一致期间不能新增风险。获预授权的同结构且前瞻合格的参数更新允许受控自动原子发布；结构改造或扩大真实资金授权须重新审定。
- Θ 可以用有限假设、稀疏因子化或连续参数近似，但不能用主观几档强度倍数或价格位移宣称完整参数不确定性；必须声明后验作用域、真实识别来源、遗漏尾部和对动作价值的影响。**不默认**展开 `|Z|×|Θ|×全部订单物理状态`；状态数不能成为任意取消数学耦合的理由。
- 无真实数据支持、执行反事实/队列未知、前瞻预测不合格或数值误差不明时，受影响风险动作明确 `ModelUnavailable/DecisionUnidentified`；Real 不降级到固定 QuoteEdge/spread/TTL。市场状态漂移可停止新增风险，不能让后台无限训练阻塞行情/私有消息。

### 5.3 Action-Dependent Generator Contract（动作条件动力学）

自有订单实际在交易所生效时，才通过物理转移改变盘口、优先权与资源；发送/ACK 不自动产生该变化。须分别建模机械盘口改变、共享消耗分配和其他参与者对报价的反应。即使采用同一函数 lambda(D,h)，不同动作导致不同 D 和未来核，仍是动作条件模型，不要求每个命令另训一套 Hawkes。

但在历史外生盘口上估计的 P(事件 | D) 并不自动识别 P(事件 | do(自有报价))。[R1] 从盘口扣除自己数量再代回特征、或直接把自己的量加入 imbalance，都不能单独证明因果反应正确。涉及改善 BBO、显著占据薄价位、跨档退出的动作，必须有响应机制及动作支持证据；否则排除出已认证动作域，而不是假设零影响。

小参与者域由 ActionSupportManifest 声明：价格位置、相对深度/单量、市场状态、延迟、时段、命令类型、数据来源和不确定性。域内可复用外部核的依据是价值/风险误差可接受，不是任意固定百分比。扩规模或越域使原证书失效。回放固定市场轨迹只能验证机械执行的一部分，不能证明没有市场反应。

### 5.4 唯一动作条件市场—自身执行—价格—财富—学习联合核

令 `X` 为已知状态，`Z` 为尚未观测的真实订单执行状态，`Θ` 为未知统计规律，`a` 是整个订单组合。唯一物理/观察核为
\[
\boxed{K(d\tau,do,dz',d\theta',d\chi\mid X,Z,\Theta,a).}
\]
`τ` 是到下一次本地真正可用观察或合法主动复核的物理时间；`o` 是实际接收到的公共/私有消息及**截至复核无消息的生存事实**；`χ` 是虽未必已通知、但在概率积分中必须计入的市场/共享订单 Fill/价格/现金/库存/费用/Funding/中途强平与退出路径。观察边缘核及后验为
\[
\bar K(d\tau,do\mid X,b,a)=\int K(d\tau,do,dz',d\theta',d\chi\mid X,z,\theta,a)b(dz,d\theta),
\quad b'=\Psi(b,a,\tau,o).
\]
本地已知事实更新 `X'=F(X,a,\tau,o)` 仅依据已收到的观察与已发送的意图；未通知物理成交保留在 `Z'` 和安全可达风险里，不能用于前视报价或假装已实现现金。

同一条未来路径同时生成：完整真实可观测 L2/交易事件、局部隐藏队列、命令受理/生效/取消竞态、全部自有订单共享的多层/部分成交、后续价格、Funding/费用/资金、库存峰值及终端清算价值。**不能**用独立成交边际乘无条件 markout、给多个订单重复分配同一波成交流、把 L2 净深度变化当确定 L3 委托，或以不存在的撮合事件作为本地提前复核时刻。自有报价的动作因果影响仅在有数据或有证据的小参与者支持域内建模，外推标 `Unsupported`。

现有 `belief_qvi.rs` 的 `K_e,ij`/无通知 `A_ij` 与批次矩阵是固定参数、局部有限隐状态下的**数值表示**，不是强制所有模型具有同样数量的隐状态。事件 survival、批次一次归一化、mark/自身 Fill/费用、潜在共同状态变化均由同一核计入一次。每份已发布核同时声明观察尺度、联合后验、动作支持、财务终端、统计/数值/结构/尾部误差和到期条件。

## 6. 队列、执行、观测和 Bayesian 更新

### 6.1 执行核

单次顺序明确的消耗事件：前方量 A、自身剩余 r、到达该价格的普通可匹配量 v 给出 f=min(r,(v-A)_+)。批次内有多事件时按潜在有序路径或等价联合核计算，不能对批次净量直接套单事件公式。

前方/后方撤单、补单位置、自身实际生效时间、部分成交和跨档消耗共同决定 A'。E[min(r,(v-A)_+)] 不能以 E[A] 代入替代。队列估计不得产生账本事实。[R4]

延迟包含 socket、受理/生效、成交、私有交付和本机处理。使用条件危险率/生存分布、命令年龄和拥堵状态；ACK 不等于生效，RTT 不等于撮合延迟。取消期间仍可成交，修改后优先权按实际规则变化。必要时 phase-type 是有误差的近似，不默认所有延迟指数分布。

### 6.2 Joint Bayesian Filtering 的必要性与输出

**要预测的是给定当前全部订单组合后的联合部分 Fill 量、真实生效/成交/通知时间、共同价格变动、库存/账户后果，而不是不可见的整条 L3。** 联合后验 `b_n(dz,d\theta)` 在实际收到 `(\tau,o)` 时按同一观察似然更新：
\[
b_{n+1}(dz',d\theta')=
\frac{\int K(d\tau,do,dz',d\theta',d\chi\mid X_n,z,\theta,a_n)b_n(dz,d\theta)}
{\int K(d\tau,do\mid X_n,z,\theta,a_n)b_n(dz,d\theta)}.
\]
无消息/未成交存活、部分成交、CancelPending、网络未知及已撤单后的右删失均须按真实策略动作条件进入 likelihood。未成交不能标成永远不成交；撤单发生后无观察的潜在成交时间不是训练标签。由已观察 Fill 和价格推算的后续 markout 不得当成另一份独立事件重复乘似然。

可见历史、订单年龄和条件执行生存/竞争危险率若对决策已充分，就不强制多隐藏状态 Queue Filter；确有重要排队位置、未通知成交与取消竞态不确定性时保留局部后验。**删除 `hidden_states>=2` 及必须有 `HawkesMark/Queue` 字段的硬性结构准入**，但空观察核或假单态仍不得通过真实前瞻/动作支持/误差资格。联合 `Θ` 允许经过验证的连续/有限/稀疏表示，不允许只用几档人工倍率冒充完整不确定性，亦不默认全部参数假设乘入物理订单目录使状态爆炸；采用有数值误差与统计证据的因子化近似。

### 6.3 真实订单反馈和可识别性

1. QR-Hawkes、市场 marks/批次/价格变化从真实公共流及其完整多档条件历史估计；不能把 `aggTrade` 或 L2 净变化变成虚构的原始委托。
2. 每个**真实自己发出的订单**记录动作前完整已知状态、模型/后验/继续价值及冻结预测、真实发送/ACK/实际生效不确定性、未成交存活时间、部分成交、撤单竞态、已确认费用/Funding、仓位与成熟后价格/可清算财富。无真实发送的 Shadow 候选没有自有 Fill 标签。
3. 主动取消是有信息的策略决策，必须联合建模；取消后未来未观察的成交时间为删失，不能视为自然独立丢失或零 Fill。各自有单共享成交量和价格路径；一个 Fill、费用或 markout 不能在似然和账本重复记几次。
4. 只观察已选择过的动作；其他价格/数量/时段的真实反事实不可直接识别。保留实际动作概率或可识别选择合同、动作覆盖、来源/缺口、样本与参数/结构误差。未识别的自身执行/价格响应不能由公开 Shadow 代替。
5. 持续前瞻预测质量、漂移和执行价值相关性决定参数/结构简化是否有意义；统计数据量随运行增加不保证自动准确，也不得为获取更多数据绕过用户授权和安全风险。

### 6.4 ModelUnavailable、动作差与冷启动

准入判据是**真实来源、已定义观察/生存/联合价格—自身 Fill 核、真实前瞻预测与成熟标签概率校准、动作覆盖、共同净财富/路径风险、完整数值/统计/结构/尾部误差与同版本继续价值**，而不是隐藏状态数或指定函数名。无法证明特定动作区域的执行分布/收益或误差足以翻转动作排序，标 `ModelUnavailable/DecisionUnidentified/Unsupported`，不得回退固定 spread/TTL/简化假模型。模型复杂度保留依据为真实预测与动作价值改进及计算延迟，而非论文数量。

比较动作必须使用相同的可观察信息、物理终端与真实可实施后续策略；有限 Θ 假设不自动覆盖全部真实规律。普通经济订单需要合格统计/风险支持；只有在用户**独立明确批准**的真实学习资金、敞口、最大损失、退出与动作支持范围内，才允许尚未证明净经济优势的识别动作，且标记为 learning exposure，不虚称已证实盈利。没有授权与可信损失边界只能继续无发送 Shadow；不能既要求零实盘样本也要求无代价自动学习所有未尝试的动作。

### 6.5 Joint Path Risk Kernel（联合路径风险）

真实路径风险变量包含首次越界时间 τ_risk=inf{u:margin_buffer(X_u)≤0 或声明的物理边界触发}、越界标志、最小 buffer/超调以及强平、ADL、退出恢复成本。将这些作为增广状态/联合核标记，与成交、mark、book、费用共同积分或保守定界。只用区间首尾安全状态不能判定区间安全；越界标志锁存，随后恢复不抹掉损失与违约。

τ_risk 可能不是 F^local 的停止时刻。交易所强平按物理机制发生，可终止相应交易机会并产生后续通知；控制器在消息到达或本地可计算的风险警报之前，不能获得提前撤单权。隐越界与本机警报是不同变量。核不得以“存活到下个观测”为条件后丢弃失败路径；正常、强平和失联分支的概率与奖励必须一起计入。

使用真实证据与 Mathematica 数学分析建立事件级积分、crossing 风险界和必要条件；Real 对当前账户/未决状态执行有界的可达敞口、保证金及合法前缀检查，不运行独立路径模拟器。连续区间 crossing 方法或有证明的上下界用于检验中途风险；仅细化时间步不能自动成为证明。硬约束只在明确覆盖的最坏可达集合/冲击域内声称成立；概率尾部与支持外风险另列。无法约束的路径风险标 unknown 并阻止新增风险，不把统计低概率解释为绝不会强平。

## 7. 单一 Bayes-Adaptive Event-Time Semi-Markov Bellman / QVI

对当前本地可观察状态与联合信念 `S_n=(t_n,X_n,b_n)`，`a_n=(u_n,\delta_n)` 同时确定**全部**现有与潜在新订单的双侧价格、数量、层数、Keep/Cancel/Amend/Replace/Wait、经授权 Reduce 及下一次合法主动复核时间。相关行情、订单私有回报先到就提前复核；没有消息直到 timer 也是观察。不可见的交易所真实撮合时刻不能成为本机提前知晓的控制节点。

定义 §5.4 的观察边缘核 `\bar K` 与联合 Bayesian 变换 `\Psi`。**唯一终端财富 Bellman 方程**：
\[
\boxed{
V(t,X,b)=\sup_{a\in\mathcal A_{\rm adm}(t,X,b)}
\int[-c^{op}(t,X,a,\tau,o)+V(t+\tau,F(X,a,\tau,o),\Psi(b,a,\tau,o))]\,\bar K(d\tau,do\mid X,b,a).
}
\]
\[
V(T,X,b)=E_b[W_T^{liq}\mid X,\text{declared exit/continuation policy}].
\]
实际账户财富变化已经通过下一物理/观察状态与终端值计入，故不能再把单笔成交/markout 当另一份收益重复加。`c^{op}` 只涵盖尚未进账户权益的实际经营成本。`\mathcal A_{\rm adm}` 包含真实市场/账户权限、所有在途/有效订单可能同时成交的库存/保证金、风险/尾损**跨时段剩余资源**、学习损失预算、模型/数值动作支持和实际请求期限。相对 Keep 更好不等于安全，更不保证未来盈利。

HJB–QVI 是该控制在连续生成元、适当光滑/边界、有限冲量与无 Zeno 条件下的**求解表示**；不是第二个策略。发送命令会消耗资源并进入 Pending；真实撮合生效、取消、部分成交及通知随后由同一联合核处理，不能在冲量和后续流中重复奖励。参数 `Θ` 与隐藏执行 `Z` 联合信念变化进入 `V` 的未来信息价值，**不加任意探索奖励常数，不使用独立成交量奖励**。

### 7.1 联合动作、订单最优停止与可计算性

- 同一决策比较整个报价组合：价格、每层数量、双侧层数、现有挂单的队列优先级、替换延迟/取消中成交、全部可能共同 Fill 的库存峰值及 Funding/退出财富，不能先单独优化每层数量、TTL、库存再拼接。
- 某一合法数量增量的净价值是`Q_W(S,a+\Delta q)-Q_W(S,a)`；没有固定盘口深度比例/固定二次库存惩罚。TTL 是 Keep/Cancel/Amend/Replace 在连续观察更新后的**随机最优停止策略**，计划复核时间与真实交易所存活时长分别记录。
- 精确全参数后验上的 Bayes-adaptive 动态规划是数学目标，不是把 `|Z|×|Θ|×全部订单执行模式` 全展开成无法运行的网格。可以采用有价值/风险误差资格的低秩/条件化/稀疏后验、公共积分和有界全组合候选，不能丢失支持动作、库存风险或共享 Fill 耦合。执行目录 4096 模式上限/每侧一槽不是最终产品可接受的功能限制。
- 热路径逐真实事件更新因果状态、Hawkes 记忆、联合信念和同一版本上的有界候选；非热持续学习路径处理成熟真实标签、完整概率校准、新参数及 continue value 构建。新模型/参数只有连同有效后验 schema、价值/误差/风险资格**原子**激活后才能影响新增风险；旧版未决订单、实际 WAL/资金不能回滚。
- 普通经济动作要求有资格的净财富比较及风险许可；没有自身真实执行样本时，仅可在**独立已授权学习预算**内尝试有界且真实可识别的探索订单，其经济优势不伪称被证明。没有用户资金许可或合法可达损失界，继续 no-send Shadow。

### 7.2 Value-Preserving State Compression Contract

完整信息状态 `s=(t,X,b)` 同时含完整可观察市场/自身订单和联合 `b(Z,\Theta)`。压缩 `\phi:s\mapsto\hat s` 必须保留合法动作、终端财富、观察的后验学习、所有共享订单 Fill 与风险可达性，或量化各个损失。固定八维市场 `features()` 不得作为所有概率模型唯一输入；相同最优档与总深度、不同第二/第三档的盘口通常不能无依据地视为同一状态。

同一动作/未来函数族满足已证明或有界的 Bellman 算子差：
```text
|(T_a I v)(s) − (I T_hat_Γa v)(s)| ≤ ε_k
T_a v(s) = E[−c_op + v(S') | s,a]
```
函数族包括可清算财富、学习后的继续价值、风险资源与拟比较策略；成交量不再需要第二套价值函数字段。状态、时间、数值、统计、参数/结构、行动支持及尾部误差分别处理，unknown 不能写零。

### 7.3 数学资格、真实统计识别与证据

证明模型内滤波闭合/受控状态压缩和真正 Binance 数据具充分预测力是不同问题。真实时间外对事件 marks、未成交 survival、部分 Fill、Fill 条件后续价格、行动选择偏差、价格/资金退出和跨时段风险分别评价；有比当前表示更强的实际预测/动作价值/延迟证据才改模型表示。数学反例和必需证明由 Mathematica 独立承担，不新增 Rust Oracle/Replay 或模拟盈利引擎。

### 7.4 Operator Error & Policy Certificate

有限 N 层参考问题，若终端误差≤ε_T、每层必要状态/共同动作和函数族上的算子差≤ε_k、策略可实施、奖励可积且算子 sup-norm 非扩张，则 `δ=ε_T+Σ_k ε_k`，近似策略相对同一支持域最优策略的损失≤`2δ+η`（η 为其在近似控制问题内部的最优性 gap）。真实时间内事件层数可随机且无界，必须另证截断 N 以外的概率和财富/风险尾界；不能以平均事件数代替。动作域 scope gap、参数后验近似、真实模型错设和路径风险约束不自动被以上界覆盖。风险可行性需独立证明或报告 Unknown。误差可翻转关键候选排序时 `DecisionUnidentified`，不能硬发新增风险。

### 7.5 唯一 Fast Path 与 Proposal

对当前共同状态、同版本核/后验/继续价值及同一资金/风险/终端，计算**唯一财富单位**的动作值：
```text
Q_W(S,a) = E_b[−c_op + U_W(t+τ,X',b') | S,a]
A_W(S,a,a0) = Q_W(S,a) − Q_W(S,a0)
a* = argmax_{a ∈ A_admissible(S)} Q_W(S,a)
```
不得输出生产 `Q_V`、`A_V`、`U_volume`、`r_volume+lambda*r_wealth` 或任何先经济约束后成交量排序。`Wait/NoNewRisk/Keep/Cancel/Reduce` 是合法候选，但 Keep 可能不安全。Proposal 带 `fact/account/order/model/posterior/continuation/risk/learning-budget` 版本、所选全体订单的价量/操作与复核时间、`Q_W/A_W`、动作域及数值/统计/尾部误差和失效截止。事实或模型变化、发送前超时重新准入；模型或数值缺口不能降级为固定 spread/qty/TTL。

### 7.6 继续价值、模型学习和安全发布

`ModelRelease` 是一个原子一致的已校准市场/自身执行/价格/财富联合核、观察/后验 schema、`Θ` 适用性、净财富继续价值、合法动作集、风险/学习委托、全部误差及真实来源版本。**不能新参数配旧 QVI 价值表**，除非有覆盖本次行动价值及风险的严格增量修正误差界。同结构参数更新可在明确预授权的模型准入、前瞻真实预测合格、价值/风险一致、持久版本成功后**受控自动原子激活**；结构改变/资金权限扩大需要人工授权。旧 Proposal 失效，真实订单/WAL/UNKNOWN 不被回滚。

热路径缓存只为同一模型/后验/账户/订单/时间/风险状态的已识别数值工作复用；不把日志/缓存命中纳入模型 hash，不通过缓存跳过任何风险/费用/时钟门。连续 posterior 和高维模型的非热拟合/全域值构建不得阻塞真实行情、私有成交和独立保护。

## 8. 模型和控制选择的论文依据

选择 QR-Hawkes 是因为条件盘口与订单流记忆共同影响到达及执行，而不是论文已经证明 Binance 上的收益。[R1–R3] 不能把聚合 L2 反演为可见全市场 L3 队列；自有排队及延迟必须在部分信息核中建模。[R4–R6] QVI、冲量/库存管理和执行时延共同决定被动报价与取消时机；不应增加固定 TTL 或独立启发式库存策略。[R7–R12]

真实 Binance 订单实验报告了成交机会与成交后收益可能负相关的现象；因此 fill、未来价格、mark、费用和退出必须来自同一联合概率/财富核，不可分别预测后相乘。[R13] 新近高维 Hawkes/QVI 研究提示计算量和数值误差边界，但无法证明本账户资金规模、执行方式或模型一定盈利。[R14–R17]

**停止维护纯合成盈利反例脚本、独立数学 Oracle 模块和仿真基准作为产品交付物。** Mathematica 用于对本项目尚未证明的核心数学条件、算子和误差命题进行独立推导；证明结果作为版本化模型文档引用，不运行另一个 Rust 证明平台。Core 中保留阻止生产错误的必要不变量和故障安全判断，不能将数学证明等同于协议/代码实测。

## 9. 数据获取、统计识别与模型预热

### 9.1 真实数据字典

唯一数据流为 §2 的官方动态事实与本地因果证据。最低保留：公开 L2 snapshot/delta、BBO、aggTrade（包括普通与 RPI 字段的适用含义）、mark/index/reference/Funding、账户费率、规则/预算、私有 ACK/成交/费用/Income、订单/仓位查询及连接/时间/健康事件。每项携带 symbol、账户匿名作用域、来源 epoch、原始接收时间、可得时间、raw hash/版本和缺口。不同字段的交易所时间含义不得混用。

**所有可查询信息尽量获取，但不是所有信息都放进高频热路径。** 没有统计增量、单位不明、信息年龄不可控或增加尾延迟的特征，可在原始事实层保留、拒绝进入 QVI 特征集。API 无法获取的未来成交、排队和撤单生效只在后验中估计，不硬编码真值。对外部 API 的遗漏须报告具体缺失字段、可用来源和失效影响。

### 9.2 两种模式内部的预热与模型发布

正常产品运行模式仍只有 Shadow 和 Real；`Bootstrap / Warmup / Admit` 是内部生命周期阶段，不新增后台研究服务。

1. **Bootstrap**：取得真实产品/费用/账户（权限允许时）、预算、源时钟及持久身份。确认数据来源和公开流覆盖。
2. **Market Warmup**：在 Shadow 的真实到达数据上建立完整盘口、Hawkes 记忆、局部队列/执行信念与无消息存活年龄；不得发任何订单。
3. **Calibration / Release Build（Shadow 非热路径）**：若已有合格 Release，仅加载冻结参数并恢复当前状态；若无，使用有适当长度、覆盖及时间分割的真实历史/持续采集样本估计可识别参数，构建联合动作条件核与继续价值。允许在预热阶段运行必要的拟合/求解，但不得阻塞低延迟事件接收。**刚启动的几十秒不能默认完成统计识别**。
4. **Admit**：检查观测法、联合 mark、队列/执行核、终端处置、继续价值、风险、动作支持、误差/不确定性证据与发布 SHA；关键缺失为 `ModelUnavailable`，保持 Shadow/无新增风险。
5. **Real Warm Start**：Real 只加载已显式批准且冻结的 Release；不自动训练、换版或每次重启用短样本重估模型。行情与自有事件只更新**状态**，不更新参数。升级必须停新增风险、撤单核账、显式换版。

训练窗口按数据覆盖与决定价值检验确定，不规定武断时间。**60 秒滚动 Debug 日志不是模型训练数据集**：Shadow 预热确有估计需要时，在同一 Core/Connector 证据链内保留必要的脱敏真实样本、统计摘要与发布可追溯索引；它们按模型证据的独立容量/有效期管理，不建设第二数据平台，也不随日常 Debug 60 秒覆盖。仅用公开市场证据不能识别自己的成交/取消时延及动作反应核；没有经许可的真实订单样本就明确该部分不受支持，Real 不得宣称全模型合格。数学结构/算法不因参数发布而隐式变化。

### 9.3 前瞻诊断与统计误差

冻结预测要先于真实观测结果；在 Shadow/Real 按可得时间把预测、条件似然/标记分布、未来标签与错误码关联。预quential 评价的对象包括事件到达、数量、盘口/mark 联合位移、无消息生存、支持外事件和含删失的自有执行分布；无交易不等于真实无机会，自身未发送报价没有成交标签。核无法识别时保持区间或 unknown。

**数值误差**（截断、插值、稀疏化、动作域）与**统计误差**（样本、参数、漂移、反事实识别）分别报告。任何单一低残差不构成真实性或盈利证明。异常留证与自动归因在 §15.5，不能另建历史重放或第二个观测数据库。

## 10. 成交量、经济目标与真实账务 KPI

### 10.1 目标优先级

**风险和合法性 > 保守净经济可行性 > 高成交量机会 > 相同可行域内的净财富优化。** 目标不是固定每日成交次数，不向 QVI 强行注入负价值成交的奖励。设 V_T 为全部真实买卖成交名义额之和（买、卖分别计一次），`W_resolved` 为包含真实费用、Funding、库存处置和运营成本后的净可执行财富。可以将高成交量表述为同一受约束决策问题：

\[
\max_{\pi\in\Pi_{\rm lawful}}\ \mathbb E[V_T^\pi],\quad
\text{s.t. }\underline{\mathbb E[\Delta W_{\rm resolved}^\pi-C_{\rm op}]}\geq 0,\ 
\operatorname{Risk}(\pi)\leq R_{\rm mandate},\
\operatorname{Capacity}(\pi)\leq C_{\rm actual}.
\]

实际控制必须是**单一时间一致的受约束控制问题**：用扩展状态保存剩余会话风险/经济承诺，或用具可复核条件及对偶间隙检查的共同 `r_volume+lambda*r_wealth` Bellman/QVI。不能仅凭每个局部候选的 `Q_W>0` 就声称全会话预期净财富非负，也不能把各自单独最优的 `Q_W/Q_V` 简单 Pareto 拼接。一个一致的候选策略必须同时满足经济、风险、资金和期限约束，禁止增加“成交量控制器”和“利润控制器”互相投票。保守净财富界必须有明示统计与模型误差资格；没有可靠下界时**不能把约束判为通过**。成交量目标不得迫使不安全的持单、频繁无价值 Cancel/Replace 或加大未识别仓位。真实资源不足时合法的 `Wait` 仍是最优候选之一。

### 10.2 单一全账户账务和分母

`V_all = Σ_j |p_j f_j|`，仅对交易所确认的实际 fills 累加；碎片成交和订单数量另外统计，不对一个完整往返再次乘二。`e_all = 10000 × [真实净交易财富（未扣固定运营成本）]/V_all`（bp），`V_all=0` 时未定义。一天经济利润为经过对账的已决净财富减外部净入金和未重复计入的运行成本。

同一自融资等价现金、官方 mark、实际手续费资产、Funding、退出深度和持仓经济价值来源于 §4，不重复将 markout、浮盈和已实现 PnL 当成三种收入。未决成交/费用/仓位保持未解决，不按零填补。净财富、风险/尾损、总成交量是三个主要结果；成交速度、maker 占比、单位净优势、回转时间、净/毛库存、请求消耗和尾延迟是必要诊断。

### 10.3 必须拆分的归因

| 类别 | 必须记录 |
|---|---|
| 实际流量 | Buy/Sell、Maker/Taker、每层订单的 price/qty、有效存活时间、部分成交与取消中成交、V_all、每单位资本周转 |
| 经济 | Realized/Mark/Executable 财富、实际费用/返佣、Funding、库存时间贡献、退出价差/滑点、网络/主机成本、e_all |
| 风险 | 所有 Live/Pending/UNKNOWN 的可达库存、保证金及未决资金、库存持续时间、退出容量、尾损与残仓 |
| 模型 | Hawkes 条件对数似然、联合标记/队列预测评分、动作 Advantage 与误差、支持外比例、证据版本 |
| 执行 | Post/Amend/Cancel/Wait、真实 ACK、最终核账、未确认年龄、请求预算及队列优先权损失 |
| 性能与可靠性 | 各阶段 P50/P95/P99/P99.9、事件年龄、WAL/网络排队、deadline miss、panic/断流/保护接管、异常报告 |

Shadow 的候选流量、报价触达或 theoretical markout 都**不是**实际成交名义额和账户净财富。任何策略优越性比较需要同样的资金、费用、风险委托、终端和实际成交证据；成交碎片不构成独立统计样本。

## 11. 盈亏平衡、容量与经济停止条件

避免在最终生产规范维护大量人为设置的“每小时成交 x 次、费率 y bp、日收益 z USDC”的情景表；其算术正确性不等于 Binance 本账户有该优势。保留以下定义，以实际费率、逐笔交易、账户流水及运营账单填写：

\[
P_{\rm day}=V_{\rm all}\,e_{\rm all}/10^4-C_{\rm op},\qquad
e_{\rm break-even}=10^4 C_{\rm op}/V_{\rm all}
\]

只有 `e_all > 0` 且真实容量允许时，`V_break-even=10^4 C_op/e_all` 才有意义。`e_all ≤ 0` 时增加成交量只会放大交易亏损，不能用于覆盖成本。若未实现仓位需要在会话终点退出，该成本必须包含在净财富边界；无深度/网络停机时不可设为零。

容量必须估计 `V(N)`、边际 `e(N)`、未平仓订单总敞口、连续同向成交后尾损、Maker share、退出深度及请求负载。更多层数或更短 TTL 可能提高交易机会，也可能损害排队价值、增大逆向选择、触发量化规则。只在实际账户订单/成交与时间外证据支持域内扩张，未识别经济参数保留 unknown。

经济停止/限制条件包括：实际 maker 费率不再为零、费用/资金规则失效、净成交优势无法可信证明、退出容量不足、连续亏损触及委托、请求/延迟资源不足或安全保护无法保证。不存在保证盈利、保证成交量或固定的月收益率。

## 12. 实时控制、订单 TTL 与阶段延迟预算

### 12.1 五种不同速率

市场事件、网络交付、Hawkes/Belief 更新、QVI 候选决策、实际发送/成交不必同频。行情可以很频繁，但每次事件不一定产生订单操作；速度优化服务于减少动作过时损失、改善优质成交，而非最大化 API 请求数量。

### 12.2 完整的联合订单控制

动作是全体订单组合 `a_t={(side_i,price_i,qty_i,manage_i,review_time_i)}_(i=1..N_t)`，包括两侧层数 `N_t`、每层报价/数量、Keep/Cancel/Amend/Replace、下一次复核与保护性退出。联合评价共享库存、同价队列竞争、冻结资金、最坏可达敞口、请求预算、资金费与终端库存。

TTL 是**最优停止/继续价值**而非固定配置秒数：将 `Q_keep`、`Q_cancel`、`Q_amend/replace` 在相同联合状态/会话终点/费用/误差下比较；状态变化或生存信息导致价值翻转时更新动作。可发布的 `next_review_time` 和本地主动取消截止时间来自已验证的模型与计算/保护预算；不能由通用常数代替。真实订单存活期限受撮合、网络和撤单未确认状态影响，必须与计划 TTL 区分。低价值不一定能立即撤单，高价值不一定允许持有过安全截止。

每个 Proposal 附 `fact_version,model_hash, candidate_set, bound, reason, valid_until, next_review, risk_version`；有新事实、过期、费用/规则变化或权限失效必须重验。有限候选搜索须报告未覆盖动作的 scope gap，不可宣称全域最优。

### 12.3 全链路时间点

| 阶段标记 | 精确定义 |
|---|---|
| `t_receive` | 数据进入本机 Connector 接收边界的单调时间 |
| `t_decode` | 验证并解码外部消息完成 |
| `t_book` | Canonical/Book/账户事实已完成原子提交 |
| `t_observe` | 完整联合观测及时间推进完成 |
| `t_belief` | Hawkes + Bayesian 状态更新完成 |
| `t_qvi` | 联合候选/误差界/排序计算完成 |
| `t_proposal` | 唯一经济 Proposal 完成 |
| `t_admit` | 风险/费用/模型/预算/authority 准入完成 |
| `t_durable` | 发送依赖事实与意图取得必需 durable 水位 |
| `t_send` | 命令进入实际网络发送 |
| `t_ack` | 明确回执或结果不明的接收时间；不等于交易所生效 |
| `t_private` | 交易所私有事件到达本机时间 |
| `t_reconciled` | 交易所查询、私有事实与本地账务完成一致核对的时间 |

`T_decision=t_proposal−t_receive`，`T_send=t_send−t_receive`，另报 `T_decode`、`T_apply`、`T_filter`、`T_qvi`、`T_WAL`、队列等待、网络 RTT、信息年龄、保护 deadline。所有进程内差值用单调时钟；跨进程/交易所时钟保留偏差和不确定区间，不用未经校准的事件时戳差冒充撮合延迟。异常事件必须保留完整阶段耗时以支持精确归因。

### 12.4 性能目标与降级

| 指标 | **第一轮目标（尚非实测）** |
|---|---|
| Receive → Proposal，P99.9 | ≤5ms |
| Receive → authorized send，P99.9 | ≤10ms |
| 关键保护/订单/私有消息 | 无未记录的丢失、无静默过期执行 |
| 健康、超时与 deadman | 不错过实际安全期限 |
| 生产内存、请求、日志和缓存 | 所有容量显式有界 |
| 真实目标服务器持续流 | 输出 P50/P95/P99/P99.9、超时和可处理吞吐 |

预算包含解析、联合观测、稀疏滤波、动作筛选、核对、WAL 和网络，不能只计 `decide()`。QVI 热路径禁止大规模全域优化、每 tick 重建矩阵或同步做 REST/磁盘重扫。先用 profiler 找到实际瓶颈，减少无效克隆、重算和锁等待；低延迟不可通过忽略风险或未持久化动作实现。若尾延迟、事实年龄或队列容量越界，优先保护撤单/核账并停止新增风险。

## 13. 风险委托、订单完全撤销与应急退出

### 13.1 风险和授权的三道门

1. **事实/合约/权限**：价格和数量网格、真实账户模式、零 Maker 费率、保证金、精确资金、交易权限、共享预算、可发送动作和文件权限。
2. **模型/经济**：联合财富/退出/路径风险、动作支持域、保守净优势、QVI 误差、连续同向成交、滑点、Funding/USDC 基差与会话尾损。
3. **生存/执行**：独占发送权与 fencing、订单 FSM、UNKNOWN、WAL 持久前置、行情/私有/账户新鲜度、应急请求余量、dead-man 和独立 watchdog 可用性。

任一门失败时不得新建风险；已有真实订单与仓位必须继续按安全计划处理。取消请求在途不释放库存/资金占用，任何 ACK 不能替代真实账户和订单状态。

### 13.2 零遗留活动订单是停机目标，不是无条件物理保证

正常关闭或故障退出的强制顺序为：

`FreezeNewRisk → FenceSender → CancelAllOrdinaryAndApplicableAlgo → Observe/Query → ReconcileOrdersAndFills → ResolveResidualPosition(approved exit policy) → FinalVerify → Clean/Unclean`。

Binance `POST /fapi/v1/countdownCancelAll` 应在 **Real 首次下单之前**为该产品成功建立，并根据健康许可续期：主进程卡死、服务器失联或账户/模型无法交易时**不能继续无限续期**。交易所按其机制在倒计时到期后尝试撤单，并不保证毫秒级同步、所有类型订单或残仓归零。独立 watchdog 发现故障后要停止旧发送者、优先发适用的主动 `DELETE /fapi/v1/allOpenOrders`，按当前 Binance 条件/Algo 订单接口逐项检查可能遗留的单，并完成后续查询确认。若交易所不存在能处理某种订单的批量取消能力，则使用实际可用的逐单撤单和核验，不能省略。

| 终止状态 | 含义 | 实际策略准入 |
|---|---|---|
| `StoppedClean` | 官方接口/私有事实证实无活动订单；账务一致且满足声明的仓位退出政策 | 重新完整启动/准入才可做市 |
| `CancelPending` | 撤单请求发出但生效或账务未决 | 不准 |
| `ResidualOrders` | 真实交易所仍有活动订单（包括适用的条件单） | 不准 |
| `ExchangeUnreachable` | 无法查询或确认活动订单 | 不准 |
| `ResidualPosition` | 订单可已清，但仍存在净仓位/退出不确定 | 仅经允许的应急处置 |

**取消所有挂单 ≠ 平掉仓位。** 要求风险归零时单独核验 reduceOnly、方向、Taker/滑点、限额及市场可用性；无法兑现必须继续记录残余风险，不得自动反手扩仓。无法联系 Binance、交易所内部故障、进程与 watchdog 同时失效等情况可能导致暂时遗留订单；规范要求最大程度减少并可查明，不能写成绝对保证。

### 13.3 硬风险与保护优先级

全部 Live/Pending/UNKNOWN 和同价多单的可能成交前缀纳入可达库存区间，保证金按真实档位和账户余额计算；不只看当前确认仓位。停止/撤单/查询/deadman 与保护性 reduceOnly 比普通做市请求优先；模型、账户或私有流不可用时不继续风险报价。应急动作仍要具备合法权限、明确日志和身份，不准绕过不可撤销的账户未知状态盲目下单。

预设资金保护额、最大单次/会话亏损、紧急退出政策、允许的交易时段与人员监管作为 RiskMandate；不写死百分比或依赖固定波动率。风险预算不会随着短期正收益被算法自行提高。

## 14. 唯一真实验收路线：Shadow Run → Real Run

**删除独立 Historical Event Replay、Synthetic Simulator、Paper Account、虚拟成交/盈亏、Fault Harness、Numerical Oracle、独立回测/策略实验平台。** 不再维护 L0–L5 六种运行级别，不构建单独 `mm-sim`；真实事件记录、订单/WAL 读取只作为生产事实恢复及异常诊断，**不是**另一个可运行的策略环境。生产数学公式的独立推导交给 Mathematica；Rust 只保留 Core 内必要的算术/协议/账务与风险拒绝检查。不要求 CI 或大型自动测试套件。

### 14.1 Shadow Run 的实际资格

对 Binance 实时 WS/REST 完成 snapshot/diff/市场事实因果提交、联合 Hawkes、Belief、QVI 和模型失效检测，记录理论报价/TTL/动作选择、阶段耗时、统计预测、支持域、残差和异常证据。公开数据足以检查盘口和部分外生预测，不足以给未发送的自有订单补造队列/成交、真实费用、PnL、取消延迟或反事实收益。没有合格 Release 应显示 `ModelUnavailable`，允许只读采集，但不能套用退化模型继续产生“可信决策”。真正 Shadow 必须以执行能力硬禁用证明不会发送任何风险订单。

### 14.2 Real Run 的独立授权和实际证据

Real 需通过经人工确认的资本/损失/权限/退出委托、真实零 Maker 手续费、全部官方账户事实、合格模型 Release、WAL/recovery、保护和交易所撤单能力，并在目标服务器验证可靠后授权。前期小额实盘是获取真实 ACK、部分成交、取消期间成交、费用、资金和排队/延迟识别的唯一直接证据之一；Shadow 无法替代。策略利润、资金利用率、尾损和容量只以合法执行的真实账户流水评价。

### 14.3 目标机最小必要检查，不恢复测试平台

发布前在目标 Linux 主机进行**明确的人工验收**：二进制/配置/模型身份、无交易权限的 Shadow 接入、公开盘口序列与时间、必需数学数值不变量、订单账务守恒、持久发送门、取消/UNKNOWN/迟到成交的安全拒绝、独立 watchdog/deadman/停机核对、实际阶段尾延迟和真实账户权限。失败应保留结构化证据，修复唯一 Core/Connector，而不是为缺陷重新建立模拟场。

可使用少量真实协议 fixture 或直接针对 Core 不变量的固定输入确认某一风险边界，但**不建设可维护的第二交易环境、策略假撮合、收益回测或独立测试 crate**。Mathematica 证明算子本身，不声称证明了 Rust parser、内存、交易所或网络；真实运行仍负责实施层验收。无需每次提交运行全量检查，按变更影响作人工定向确认；没有 GitHub Actions、持续 CI 或定期无人值守实验。

### 14.4 经济准入结论

必须分别标注 `MathSupported`、`ModelCalibrated`、`ShadowOperational`、`ExecutionVerified`、`EconomicEvidence`。这些是证据属性**不是运行模式**；前者不会自动升级后者，任何 Shadow 价格/订单触达都不能报告为实际成交或真实净收益。

## 15. 唯一运行底座：执行、恢复、日志、保护与部署

### 15.1 Core 原子事实与数据健康

Connector 对每个输入保存原始证据引用、连接/序列 epoch、socket receive 单调时间、交易所时间字段类型和接收错误。唯一 Core 单写者在完整 batch 校验后原子提交：L2 Book、交易/mark/reference、账户订单/资金和模型观测。Snapshot/Delta 缺口、覆盖失效、数量网格非法或重要 feed 过期会锁定相关风险，不能用单条 ticker 或 partial delta 冒充完整盘口。

健康独立维护 `book/trade/reference/private/account/model/execution/storage/protection` 各维度，带状态、最后成功、时钟/证据及到期，不允许配置注入 `Healthy` 绕过必要依赖。风险、执行及模型使用各自依赖的健康集合；低优先级显示诊断不能阻塞接收私有成交及保护任务。`mio::Poll` 事件驱动，允许有界工作线程，禁止固定 sleep 轮询或无界消息队列掩盖积压。

### 15.2 订单 FSM、账务与持久准入

命令与订单事实分开：`Prepared → Durable → Sent/Unknown → Pending/Confirmed/Rejected/Reconciled`，Live 可同时 CancelPending。所有 Intent、clientOrderId、exchangeOrderId、generation、实际成交 ID、真实费用和 Funding 必须可去重。发送前先证实依赖事实及本次风险/请求预留 durable，并核对最新事实版本、风险、零 Maker、权限与保护；超时或 socket 不明绝不按目标盲目重发。

自有成交、网络 ACK、账户增量和 REST 查询不是三次收入；按真实身份合并，部分成交立即调整可能库存，迟到手续费补账，UNKNOWN 继续占用风险/预算直到核验。WAL 和 checkpoint 是生产恢复的必要证据，不属于“历史策略回放”；禁止删除其实际恢复读取、完整性与 schema 兼容。没有可核验的原始/账本证据，不能猜测退出已经完成。

### 15.3 卡死、异常信号与独立撤单

启动取得单个发送 authority，防止双实例重复下单；watchdog 的安全接管必须 fencing 旧主进程并限制权限。Real 首单之前要求 countdownCancelAll 生效，续期仅在主进程健康、保护/私有/账户检查有效且可继续安全经营时进行。暂停、panic、SIGTERM/SIGINT、stop 指令、网络失联、磁盘容量不足、WAL 不可持久化、订单/模型状态错误进入共同的 `Freeze/Cancel/Reconcile` 安全入口；不依赖普通交易线程继续运转才能启动保护。

主动批量撤单、单独核验 Algo/条件单、查询未决、真实 fills 与仓位、可能的 reduceOnly 退出按 §13.2 执行；网络/交易所无法确认时保留 `Unclean` 和真实残余信息。Watchdog 不是策略进程，不发送新风险报价、也不在主进程失效后无条件刷新 deadman。只靠 systemd 重启、断开 WebSocket 或收到 HTTP 成功**不构成**撤单完成。

### 15.4 60 秒正常日志、关键 WAL 与容量

将运行证据划为三层，避免维护一个永不结束的“全量研究数据库”：

| 层 | 保留规则 | 写入内容 |
|---|---|---|
| **Rolling Debug** | 默认**60 秒**窗口，可在 30–60 秒内按运维选择；另加硬字节/磁盘上限，满时正常内容覆盖或降级 | 原始行情必要引用/采样、完整近期模型状态变更、候选/阶段耗时、正常消息诊断。使用有界高效二进制环或预分配文件，不对每次市场事件同步 fsync |
| **Critical WAL / Account Evidence** | **不受 60 秒覆盖**；所有活动/未核销订单、UNKNOWN、真实成交、费用/资金/权限及恢复链条长期保留至闭账并满足合规/审计政策 | durable intent、发送/应答、私有/REST、订单 FSM、资金账务、风险锁、模型/发布 identity、恢复水位 |
| **Incident Bundle** | 异常触发冻结前窗口、故障时及可得到的后续窗口；独立持久化，按严重等级与未解决状况保留 | 输入/raw hash、feed/epoch/时间、预测与真实观测、数值残差、联合状态摘要、所有阶段延迟、系统负载、第一处分歧、可疑原因及已知未知 |

正常数据循环缓存允许有限断电损失；涉及发单和恢复的关键 WAL 不能因此丢失。Incident 触发不能只在 RAM 中冻结，必须在可用持久介质及时封口；若磁盘/写入能力失效，则阻断新增风险，并让独立保护机制继续接管。Sensitive key、签名请求、个人数据和账户密钥永不写入普通日志。日志每层均有容量、轮转、保留及存储耗尽的强制语义。

### 15.5 模型自诊断和异常归因

模型在真实结果可得后计算**前瞻预测误差**而不是只比较同一数据拟合值；至少覆盖：

- **数据异常**：序列缺口、book 跨价/覆盖错误、流停止、时钟/规则过期和错误源。
- **统计异常**：`I_t = -log P(Y_t | F_(t-))`（在声明的合法观测尺度上）、无消息 survival、联合 marks/队列预测偏差、支持外质量；阈值由发布分布、误报成本和证据量确定，不设通用魔法 0.3。
- **数值与决策异常**：后验概率/归一化非法、CTMC 截断/插值误差升高、候选动作价值界交叠导致排序不明、时钟/期限失效。
- **执行和账务异常**：UNKNOWN、成交发生在 CancelPending、迟到/重复 ACK、私有/REST 不一致、费用结算缺口、残单、WAL/fencing/deadman 失效。
- **性能异常**：各阶段 P99/P99.9 超限、过期 proposal、队列积压、磁盘/CPU/网络瓶颈、保护 deadline miss。

对每一事故形成结构化 `incident_id, severity, trigger, code/model/config/fact identity, before/after evidence, measured_vs_expected, suspected_layer, unknowns, safe_action, repair_hint`。自动聚类相同原因、保留显著大误差与失败边界，直接报告“在哪一层开始失真”；报告 **suspected** 不得冒充已确认根因，禁止自动改生产策略/发布新参数或用事后结果回写原决策。

### 15.6 真实部署与版本化升级

本地（包括 macOS）开发、检查与 Mathematica 数学推导；**在兼容目标 Linux CPU 架构/ABI 的受控构建环境**用锁定 Rust toolchain、`Cargo.lock` 和 Release profile 构建。不得简单将本机 macOS 原生二进制复制成 Linux 进程，也不应在负载中的真实做市服务器编译并抢占资源。

发布产物为不可变 `binary + binary_sha + Cargo/source_sha + model_release_sha + configuration_schema + risk_mandate + data/rules/fee snapshot identity + manifest`；实际动态交易所事实仍需启动重新查询，不因 manifest 存在而视为永久有效。推荐通过 SSH 上传、SHA 核验、原子 `current` symlink 切换与 systemd 进程管理；生产主服务 + 受限安全 watchdog 足够，不建 CI/Kubernetes/多微服务部署平台。

建议目录合同：

```text
/opt/mm/releases/<sha>/mm + manifest.json
/opt/mm/current -> releases/<sha>
/etc/mm/instance.json + credentials.env
/var/lib/mm/model/release.json
/var/lib/mm/state/*.wal + checkpoints
/var/lib/mm/logs/rolling + incidents + reports
```

文件及密钥权限最小化、无提现/转账授权；TLS host/证书、交易环境、区域许可和代理明确核验。账户/地区拒绝必须锁定，不允许切节点规避。部署步骤：

1. 在相容 Linux 构建环境产出并核验不可变 Release；上传到隔离的版本目录，不覆盖运行中二进制。
2. 停止 Real 新风险，取消/对账旧订单，按委托处理仓位，保留 WAL 和未知状态；**不能**直接 kill 后让新版本冒险重发。
3. 在服务器启动 Shadow（真实公开流、硬无发送）确认数据、完整联合模型、数值、日志、保护和尾延迟；无合格 Release 保持只读预热。
4. 单独核验真实账户 API、零 Maker、资金、交易权限、deadman/watchdog、有效模型和预算；用户明确授权后运行受限 Real。
5. 升级/回滚均走版本/模型/WAL 兼容确认、撤单/账户重对账。软件回滚不能撤销已发生的真实成交，也不能恢复旧权限许可。

### 15.7 停机、恢复与发布准入状态机

`Boot → Recovering → ReadOnly/ShadowReady → ModelReady → RealAuthorized → Stopping → StoppedClean/Unclean`。任何旧授权、私有健康、租约、deadman 成功状态都不得跨进程重启继承；必须查询交易所。重叠 REST 与私有流避免非原子快照丢事件。未知订单/外部交易/重复程序活动使独占假设失效并冻结。退出等待有上限；超过期限不报 clean，保留 watchdog 和交易所撤单倒计时保护。

### 15.8 计算调度和证据隔离

网络 I/O、低频 REST、完整日志落盘、报告、模型发布构建不持有事实提交锁，也不能阻塞私有消息或保护 deadline。生产 QVI 是 bounded Fast Path，参数估计/全域值求解只能发生在 Shadow 预热发布阶段，不能偷塞进 Real 事件循环。缓存加速只能引用不可变模型与当前事实版本；所有有界队列溢出必须明确标记源失效/处理未知，不能静默丢弃账户或订单事实。

## 16. 唯一实施顺序和验收判据

**不要为每个阶段添加新的运行模式、crate、测试目录或研究模块。** 所有工作按同一条从真实 API 到真实交易的垂直主线完成。目标规范不意味着已完成，关闭项目问题必须附当前 main 和目标服务器上实际支持的证据。

| 顺序 | 交付内容 | 完成定义 |
|---|---|---|
| **P0 收敛** | 删除 `mm-sim`、历史/模拟/回测入口及无用依赖；只剩 Core 与 Connector | workspace、命令、文档、部署均无残余模拟器引用；WAL 恢复功能未被破坏 |
| **P1 真实事实** | Binance 最新产品/账户/费用/规则/预算/公共与私有数据合同 | 无动态硬编码；缺失/过期与真实权限错误 fail closed |
| **P2 完整模型** | 联合 Hawkes/Belief/执行和财富核、受控预热、冻结 ModelRelease、QVI 继续价值 | 真正 Shadow 产生有界联合订单候选或明确 ModelUnavailable；不可识别项不伪称通过 |
| **P3 自适应做市** | 双侧联合层数、价格、数量、TTL、撤改单、库存与高成交量约束 | 输出单一 Proposal，能够解释每层 Keep/Cancel/Replace 与价值/风险/延迟 |
| **P4 生产安全与观测** | 全部订单停机撤销、独立 watchdog、WAL/账务、60 秒日志、异常报告、全链路耗时 | 真实接口和目标服务器核验，未完成时阻断 Real |
| **P5 部署及真实经济** | Linux 不可变产物、目标机 Shadow、用户授权 Real、账户净财富与容量 | 能安全安装/升级/恢复；真实经济结论只来自真实成交/费用/退出 |

数学已知定理不重复建立工程 Oracle；项目特有的新数学条件与误差证明用 Mathematica 工作簿及可审阅推导，映射到冻结模型字段。实施检查只覆盖真正可能损失资金的协议、数学数值、订单安全和性能边界，人工在目标 Linux 上按改动范围执行；**禁止恢复 CI、每提交全量检查、模拟盈利回归或第二套执行状态机**。

三个独立结论必须分开报告：`EngineeringOperational`（工程/恢复/安全）、`ModelSupported`（已校准联合模型/误差及动作域）、`EconomicPositive`（真实账户费用后的统计证据）。首次 Shadow 不代表任何 Real 授权；小资金真实样本不代表已验证高成交量规模。

实施权威：本规范定义唯一目标；[实施状态](IMPLEMENTATION_STATUS.md) 只跟踪代码已完成/未完成，[运行手册](OPERATIONS.md) 只写当前可执行命令及目标操作边界，[部署说明](../deploy/README.md) 和[示例说明](../examples/README.md) 不得覆盖目标规范；[AGENTS.md](../AGENTS.md) 约束贡献者。任务以 [唯一总控 Issue #107](https://github.com/highfreqymjz/binance-usdc-mm/issues/107) 和其 P0–P5 子任务实施，不允许旧 Issue/PR 的模拟、CI、三 crate 或另一套经济目标重新成为交付依据。

## 17. 迁移与唯一所有权合同

### 17.1 Cargo workspace：两个 crate

| crate | 唯一 owner | 主要模块 |
|---|---|---|
| `mm-core` | 唯一状态/数学/执行准入内核 | `facts/book/joint(hawkes,belief,qvi)/wealth/risk/ledger/orders/wal/recovery/model_release/decision/latency` |
| `exchange-connectors` | Binance 网络接线、服务与部署工具 | `binance public/private/rest, account/rules/fees, adapters, session/daemon, execution transport, watchdog, incident reporting, CLI` |

`mm-sim` **整个 crate 退出 workspace 并删除**，不保留别名、空壳、独立 offline replay package 或默认依赖。必须保留的生产级校准/Release 工具迁至 Core 的 Shadow 预热非热路径，官方 API 数据采集和环境接线迁至 Connector；无法识别/未受支持的历史辅助功能可以直接删除。禁止同一订单簿、ModelRelease、订单 FSM、执行和账务在不同二进制里各实现一遍。

### 17.2 两条运行路径，共享一套计算

```text
Shadow:
 Bin WS/REST -> Connector -> Canonical Core -> Observe/Hawkes/Belief/QVI
                                       -> Candidate + bound + latency + incident only
                                       X no execution socket / no fabricated order FSM

Real:
 Bin WS/REST/private/account -> Connector -> Canonical Core -> Observe/Hawkes/Belief/QVI
       -> Risk + Fee + Budget + Model + Fencing + Durable WAL
       -> Connector real execution -> real private/REST -> same Core facts/ledger
```

无第三条 `Replay/Simulation` 运行路径。运营状态/status、只读录制、错误诊断和预热只是上述模式内部的非策略职责；内部处理证据以真实时钟/真实持久水位为准。恢复读取 WAL 是 Real/Shadow 对应权限下的事实恢复行为，不是历史执行策略重放。若没有真实私有订单/成交，不能通过任何开关制造私有结果。

### 17.3 数据/权限/失败接口

- `RawReceive → CanonicalFrame → JointObservation → BeliefState → Proposal → Admission/NoSend → DurableIntent → Sent/Unknown → PrivateFact/REST → Ledger` 为唯一路径；ModelRelease 的身份与语义 hash 随全过程绑定。
- Core 输入可包含真实 WS、REST 与定时推进，但不能读取未来数据、未经验证来源、虚构私有 fills。Connector 不插手经济价值比较；Core 不发起签名 HTTP。
- Shadow 使用没有真实发送能力的 `ExecutionCapability::Disabled`，即使配置错误或程序误调用也必须无法创建风险订单。Real 的单一临界发送门再次核验所有权限及最新状态。
- 任何协议/序列/账户/时间/模型/费用/磁盘/权限错误显式成 typed failure；UNKNOWN 不变成成功/拒绝猜测。失败不回滚已经真实发生的账户与成交事实。
- 共享队列有界，单写者事实可复算；诊断和数据过期不能改变安全结论，版本 hash 不包含命中率或调试计数。

### 17.4 必删内容及迁移门

| 清理对象 | 最终状态 | 执行注意 |
|---|---|---|
| `crates/mm-sim/`、`mm-sim-replay`、历史与执行回放命令 | DELETE | 先从当前调用图移走真正需要的 Release/校准字段；不保留兼容 CLI 空壳 |
| Synthetic Market、Virtual Venue、Paper Fill/PnL、历史策略收益回测 | DELETE | 不得通过改名为“诊断”重新引入 |
| 独立 numerical Oracle、随机/枚举市场演示、独立 Fault Harness | DELETE | Mathematica 保留新数学命题的独立论证；Core 保留必要不变量与实际故障安全检查 |
| 多个旧 `runner/strategy/orderbook` 镜像 | DELETE/MERGE | 只有唯一 Core/Connector 代码有写状态权 |
| 旧 `calibrate-release`/`build-release` 独立入口 | MERGE | 迁移为 Shadow 预热及显式发布的非热流程，不在 Real 自动训练 |
| 旧 Recorder 或采集脚本 | MERGE/DELETE | 已在 Shadow 数据入口完成同等真实采集后删除重复工具 |
| 旧研究数据、fixture 与过期配置 | DELETE | 不删除交易恢复仍引用的 WAL/schema、实际账务及必须处理的 UNKNOWN |
| 必需代码内核、关键安全检测 | KEEP | 对动态事实、时间、风险、账务和发送行为负责 |

不得先删除 WAL 恢复读取后才发现真实活跃订单无法核对。删除前核对当前 main 的代码调用、功能 owner、真实账户事实依赖；只迁移最终目标真正需要的部分，避免为兼容旧测试无限增加适配层。

### 17.5 文件、部署与文档的关闭条件

`Cargo.toml` workspace、源码 imports、`README/AGENTS`、部署脚本、运行手册、实施状态和 issue 所述“最终架构”应与**两个 crate、两种模式、零独立模拟框架**一致；不要求当前变更同时完成实际 Rust 清理，但必须列出待删差异及优先级。删除不以减少代码行为唯一标准，完整保留真实订单安全、账务、模型一致性和恢复所需能力。

## 18. 研究与 Binance 官方接口依据

官方规则按目标产品及账户在发布时复核。下列论文用于模型与算法选型，各自的实证结论限于其数据和假设。

| 标识 | 来源 | 本文采用的结论与限制 |
|---|---|---|
| B1 | [Binance USDⓈ-M Account](https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/account) | 真实佣金/账户量化规则等查询能力；响应示例不是本账户费率或阈值 |
| B2 | [Binance Market Streams](https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-streams/market) | 聚合成交交付及普通/RPI 数量语义；不等于完整原始委托流 |
| B3 | [Binance Trade](https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/trade) | 下撤改单及保护能力，修改重新排队；文档不代表账户实测 |
| B4 | [Binance Public Streams](https://developers.binance.com/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/ws-streams/public) | 深度/ticker 与观测范围；不从更新频率推出成交频率 |
| R1 | [State-Dependent Hawkes](https://arxiv.org/html/1809.08060) | 盘口/事件耦合与估计；一般遍历性不能自动外推 |
| R2 | [Queue-Reactive Hawkes](https://arxiv.org/html/1901.08938) | 记忆与队列反馈的实证用途；Eurex 证据非 Binance 收益 |
| R3 | [Persistent Order Flow](https://arxiv.org/html/2003.05958) | Hawkes HJB 与指数核近似；不补齐本系统全部执行机制 |
| R4 | [Queue Position Valuation](https://moallemi.com/ciamac/papers/queue-value-2016.pdf) | 队列静态/动态价值；公开 L2 仍需识别 |
| R5 | [Partial Information Market Making](https://arxiv.org/html/1902.01157) | 给定动力学后的过滤与控制；Bayesian 不自动创造正确模型 |
| R6 | [Hawkes from Count Data](https://arxiv.org/html/2003.04314) | 特定平稳线性模型的聚合估计；不等于聚合 L2 完全可识别 |
| R7 | [Convergence of Implicit QVI Schemes](https://epubs.siam.org/doi/10.1137/18M1171965) | 非局部数值一致性等条件；需重新检查我们的方程 |
| R8 | [Value Equivalence](https://arxiv.org/html/2011.03506) | 以规划所需算子评价模型；非现成交易盈利保证 |
| R9 | [Markov Renewal Trading](https://arxiv.org/html/1310.1756) | 相关价格/订单流的低维控制参考 |
| R10 | [Predictive State Representations](https://proceedings.neurips.cc/paper/2001/file/1e4d36177d71bbb3558e43af9577d70e-Paper.pdf) | 用动作条件预测表示信息状态；充分性需检验 |
| R11 | [Robust Dynamic Programming](https://pubsonline.informs.org/doi/10.1287/moor.1040.0129) | 不确定集合的矩形性与鲁棒递推边界 |
| R12 | [Market Making with Latency](https://arxiv.org/html/1806.05849) | 模型内正利润/零利润条件；不套用具体阈值 |
| R13 | [Market Maker's Dilemma](https://arxiv.org/html/2502.18625v2) | 成交概率/成交后收益的权衡；费用、期间、残仓口径不能迁移假设 |
| R14 | [Order Placement under SD Hawkes](https://arxiv.org/html/2610.37324v1) | 需求与动态规划连接；二次库存和实验比较不证明本系统优越 |
| R15 | [Hawkes Impulse Control](https://arxiv.org/abs/2510.26438) | 高维 QVI 与数值困难；模拟 Sharpe 不代表实盘 |

| R16 | [Time-uniform confidence sequences](https://arxiv.org/abs/1810.08240) | 适用条件下允许持续查看与可选停止；不自动覆盖自适应重尾交易收益 |
| R17 | [The Good, the Bad, and Latency](https://doi.org/10.1080/14697688.2025.2515933) | Bybit/Binance 主动执行的延迟选择效应；不能直接证明 币安被动排队收益 |

既有文献只为数学结构与工程约束提供依据，不构成真实账户收益证明。Binance 端点、订单类别、请求限额与费用必须在发布时再次确认；本规范不复制静态响应示例作为运行真值。

## 19. 生产计算算法与精简技术栈

### 19.1 只为真实做市保留计算

- Rust：`mm-core` + `exchange-connectors`。沿用已验证的 `mio::Poll`、TLS/WebSocket/REST、精确整数 atoms、单写者、WAL 和有界工作队列；无需为“现代化”引入另一个通用 async runtime。
- QR-Hawkes：在收到当前可观测联合事件后更新指数记忆与条件强度；无消息也必须推进 survival。
- Bayesian：小型局部稀疏联合隐藏状态的前向滤波（数值稳定归一化）；不能按均值独立恢复自己 queue/fill。
- QVI：有限时间共同财富核，Shadow 预热时构建/加载合格继续价值，Real 热路径只对有界联合候选做配对 Action Advantage 与风险/置信决策，不实时求解整个 PDE，也不自动训练模型。
- 执行：原子事实、真实请求、双轴状态机、资金/订单可达暴露、独立保护；所有必要依赖在 durable 后发送。
- Mathematica：仅承担项目尚待证明的数学命题与误差界的独立证明/可视化，不构成第二个生产模型或独立 Rust 验证模块。

### 19.2 联合滤波与决策的数值合同

指数 Hawkes 记忆按因果时间单调递推。CTMC Uniformization 只在适用的局部生成矩阵和合法近似下使用：
\[
P(\Delta t)=e^{-\nu\Delta t}\sum_{n=0}^{\infty}(\nu\Delta t)^n R^n/n!,\qquad \nu\geq\max_i(-Q_{ii}).
\]
若参数/市场特征在区间内变化，需合法分段、增广状态或误差界，不能误把固定矩阵指数当真实非平稳核。周期批次观测只使用完整批次联合核，不重复计算 CTMC 生存项；非法归一化、零支持和未知误差都阻断新增风险。

动作评价使用同一信息、终点、费用、路径风险与联合转移核，分别对**真实净财富**与**真实成交名义额**计算条件继续价值及配对动作差：
\[
A_W(S,a)=Q_W(S,a)-Q_W(S,\mathrm{Keep}),\qquad
A_V(S,a)=Q_V(S,a)-Q_V(S,\mathrm{Keep}).
\]
为避免高成交量驱动负价值行为，§10 的受约束排序必须先满足风险、合法性和有资格的保守财富条件，之后比较成交量继续价值及财富价值，并分别跟踪误差。`Keep` 不一定安全，因此还需与合法 `Wait/Cancel/NoNewRisk` 的约束比较。候选的价格、数量、层数、下一复核和撤改策略联合选择。误差证书只适用于其证明的动作/状态支持域，没覆盖真实数据错设时不可自动称为收益保证。相对 Keep 更优也不自动意味着绝对净盈利。

### 19.3 热路径优化方向

复用预计算的稀疏转移结构与模型参数、原子/定长容器、已分配的工作区和公共候选积分；不在每个行情事件 clone 全模型、对所有数据反复 hash、构造巨大矩阵或做无界全组合搜索。数值界、状态压缩与候选搜索范围独立记录。先以 §12 真实服务器阶段耗时定位瓶颈，再决定具体容器、解析器或 CPU 优化；不为理论极限性能引入 DPDK/GPU/microservice。

### 19.4 依赖、日志及实施门槛

生产不可依赖 `mm-sim`、数据仓库、Mathematica、仿真求解器或回测库。Shadow 预热所需统计估计、继续价值构建函数可以作为明确的非热目标/能力与 Core 共存，打包时不能占用 Real 决策资源。`Criterion/proptest/loom/数值 Oracle` 等不再是必须维护的独立项目模块或上线证据替身；必要的实现安全不变量仍应在目标服务器直接验证。

第一轮目标：Receive→Proposal P99.9 ≤5ms、Receive→Authorized Send P99.9 ≤10ms；关键安全期限错过、无记录订单丢失、静默私有消息缺口为不可接受。所有指标需真实服务器实测，不能以人工事件生成器的结果宣布达标。


# 实时运行、保护与恢复

## 系统清理原则

新路径接管并通过恢复、核账与学习验证后，一并删除退役的实现、旧格式读写器、兼容分支、命令、配置、部署引用、专用测试及操作说明。生产只接受当前格式。释放旧数据前，先核对权威事实、未决义务及消费水位已完整交接。

本项目服务于单人维护、单交易对、双核服务器上的盈利型做市系统。每项复杂度都按三点判断：是否影响真实盈利能力，是否可能造成资金损失、重复下单或无法恢复真实仓位，是否影响模型依据真实数据持续自适应。三项均不受影响的功能应删除或合并。保留最小可靠的权威事实、未决义务、唯一账务入账、学习增量和恢复状态；优先消除重复持久化、重复归档认证、重复诊断、配置与入口。迁移必须先切换并核实实际消费者，不得削弱风险保护或未经授权开启真实交易。历史运行证据保持原样。

本页记录操作与核账流程，目标数学及生产行为统一遵守[最终设计](FINAL_SYSTEM_DESIGN.md) §11–13。具体 CLI/服务操作须与已安装版本核对；源码基线和未完成事项见[实现状态](IMPLEMENTATION_STATUS.md)。现有依赖 WAL 的恢复尚未迁移前，不得删除其输入。

**启动与预热。** 核对构建身份、账户授权、时钟、合约规则、请求额度、逐仓单向 5× 设置与实际费率。读取当前持久状态，获取盘口快照并桥接增量，核对仓位、活动订单、未决意图和私有成交。Trader 从 Core 检查点与 WAL 恢复已安装的模型与控制快照、最近决策和市场记忆形成时刻；Learner 从自己的检查点恢复市场样本、执行统计、已完成证据窗口与乘子。准备度按模块判定：市场律由公共 Learner 的现任候选资格给出，执行律以真实自身订单识别，快照资格四项随发布，Trader 在覆盖缺口后按新形成切面核对绝对初始记忆上界，将其衰减残余传播到当前决策。公共 Shadow 不发送；Real 自身参数未知时仅允许独立授权且风险有界的识别单。策略覆盖、事实新鲜度或授权不足时关闭相关新增风险。

**当前报价执行。** Learner 按账户切面构造库存格，基于共享执行模型建立等待与合法报价参考动作，使用统一经营流量和 `InventoryPolicy::solve` 计算有限期库存价值，进行有界参考策略改进，并把逐库存报价动作与库存值及相邻差值发布到 `ControlSnapshot`。Trader 在决策切面按实时库存查询已发布动作，经现有订单协议生成目标变化，并复核账户、报价合法性、风险及发送授权。盘口更新不会触发 Trader 侧的续值计算或经济报价排序。Shadow 禁止发送；Real 发送继续受独立授权、租约、watchdog 与交易所撤单保护约束。当前实现仍未覆盖多在簿订单协调及已生效/未决/部分成交余量的队列条件续值，因此这些分支会阻止相应动作合格发布，端到端运行状态为 NotVerified。

Learner 两个工作器在 `learner` 进程内按 `--poll-seconds` 读取 `core-committed.json` 并消费同一份已提交 Core WAL。公共 Learner 维护 QR-Hawkes 候选并提交 `public-committed.json`。控制 Learner 读取现任候选与从 Core WAL 派生的自身订单学习事件，维护触价与执行增量，在 `core.mandate.operating` 下核对局部续值证据、更新乘子，在 `control-publication.json` 中原子发布模型和适用的 `ControlSnapshot`，状态写入 `control-learner.json`。Trader 的生命周期 tick 读取发布：模型须绑定当前合同指纹、合约和授权终点 T；快照须绑定已安装模型和经营授权指纹；安装以 `InstallModel`/`InstallControl` 事件持久化，`model_lifecycle.json` 记录阶段、安装次数、记忆重形成次数和拒绝原因。模型故障锁存后，在库存平、无未结义务并完成账户核账时以 `RetireModel` 结束 epoch，等待新的发布。参考策略证据缺失、过期或无法覆盖在途订单分支时，不执行普通报价动作；独立授权识别、保护与核账按各自合同运行。

账户 Shadow 用交易所能力和真实账户事实评估与 Real 相同的决策。其运行配置须指定 `account_observation`，REST transport 在驱动内限制为 GET，执行配置、交易租约和控制 socket 均禁止。公共 Shadow 仍要求禁用下单、撤单和减仓能力；它没有官方费率，Trader 缺少官方费率时记录决策拒绝。

**无回放恢复。** 原子提交当前账户/订单状态、去重水位与未决命令索引。发单前持久化唯一意图和命令身份。重启获取新租约并隔离旧发送者，逐个向交易所查询未决订单，按真实成交身份核销。针对断流窗口查询成交及费用，按去重身份补记缺失事实。请求结果不明时保持 UNKNOWN 并占资，禁止盲目重发。快照损坏或账户无法对齐时冻结增险，保留撤单与核账，报告未结义务。当前格式 WAL 和检查点共同恢复已提交事实及未结义务。Learner 从已提交检查点及消费水位继续处理必要增量。

**到期和停止。** 固定 T 到达后撤除增险单，继续核对在途命令。后续在有效处置授权内可被动退出或使用 reduce-only Taker 减仓，期间继续计费并记录真实库存。处置授权到期遗留仓位须告警并移交。记录停机时的仓位、未决命令、成交水位和责任人。

[部署与运维入口](../deploy/README.md) · [首次连接](#首次连接) · [验收](MATHEMATICAL_ACCEPTANCE.md)

**主动减仓。** 记录触发原因、被动基准、预估深度成本、费用、价格边界和可能库存。生效前后均核对在途命令。部分成交或拒单后按真实余仓重新评价，未确认时继续占用减仓额度。模型不可用或保证金危险时立即冻结增险、撤单并核账；紧急主动处置仍须符合已授权的范围、可核验盘口和单向减仓条件。

**无回放事务边界。** 当前状态、去重身份、水位与未决意图使用同一原子持久提交；发送必须在该意图和资金义务持久化之后。崩溃于发送与 ACK 之间时先按唯一订单身份查询，不盲目重发。Learner 原子提交统计、消费水位、参数身份与待成熟标签，恢复只消费新事实；缺口重新核账或在线预热。公共 Learner 读到已提交的盘口失效记录时立即关闭当前覆盖段并结算最后一段有效的递推统计。恢复须认证 WAL 书签锚点及其连续后缀，缺失锚点时拒绝书签恢复。回收前核对 Core 检查点覆盖、两个 Learner 的已验证消费水位，以及仍需查验的 WAL 事实。

在有界 Runlog 中查看 `category=fault`，用 `wal_seq` 关联权威事实、保护动作和恢复结果。Runlog 启动失败或事故诊断不完整时查看服务 stderr 和已配置告警端的 `incident_diagnostics`。交易保护仍由权威持久化、磁盘预算、核账和独立 watchdog 决定。停机和恢复时继续核对待入账成交、终态与在途命令，订单终态须和权威账本一致后才计为已结清。WAL 留存水位按消费者报告：`core_checkpoint` 记录 `public_learner_through`、`control_learner_through`、`reclaim_through`、`first_retained_sequence`、`retained_sealed_segments` 和 `wal_budget_used_bytes`。见[故障记录](../deploy/README.md#故障记录)。

**聚合成交时钟与覆盖。** 原始单调采样缺失、与排序接收时间不同或接收时间未严格递增时，Trader 把市场状态标记为降级并拒绝决策，权威收据仍入账。公共源出现已识别缺口或盘口失效也使市场降级。覆盖恢复后以 `MarketRecovered` 事件从静止重新形成记忆。Trader 要求发布的初始记忆上界涵盖该形成切面，通过首达概率和成交分支传播残余误差。缺失上界时记录拒绝，有界时按当前动作的价值区间判断。运维在 WAL 和生命周期状态中核对降级、恢复及拒绝原因。

**公共候选评分。** 公共 Learner 按接收时刻将原生聚合成交归入批次，数量以整数 lot 保存。覆盖段的首个有效协变量边界用于初始化记忆。后续相邻端点构成覆盖区间，计数似然使用区间起点的状态积分，同刻标记按无序多重集合评分，空批次也计入。标记在端点共同激励记忆，端点盘口协变量从下一段生效。采样时钟倒退或因排序更改的成交收据结束覆盖。预热和前瞻评分都要求候选通过分通道计数与空批次的校准诊断。前瞻晋升还要求现任、候选与泊松基准使用相同覆盖和标记，且候选似然高于两方。检查点保存计数诊断。控制 Learner 从 `public-committed.json` 读取已提交的现任候选。当前格式见[实现状态](IMPLEMENTATION_STATUS.md)。目标机验收状态为 `NotVerified`。

**执行律识别。** 控制 Learner 从已提交的 Core 事件提取自身订单的尝试、交易所确认、成交与终态，并按已静止订单的前方区间、实际服务量与成交结果估计结构成交危险率修正 δ（向零收缩，样本要求 n₀ 取自识别授权）。服务比例按可成交暴露内的实际成交识别，激活延迟按带确认的持久尝试识别；达到识别授权声明的最少成交数和延迟样本数前保持未识别区间，快照的统计适用域资格为假，Trader 只能按识别授权发最小合法量的 Post。识别单由实验损失预算按最坏退出成本预留，成交或终态后结算。

**决策日志。** Trader 把每次决策异步写入有界 `runlog`：`decision_taken` 记录快照身份与已发布库存动作或识别动作，`decision_refused` 记录拒绝原因（市场降级、预热、支持域、无费率、快照过期、时钟回退或当前订单状态无法落实目标）。`operational_rates` 窗口记录 events、decisions、chosen、unknown、refusals、sends、fills。范围超限的日志条目标记 `diagnostic_oversize`，观察报告中的 `runlog_dropped_records` 记录本窗口日志队列丢弃数。

**背压与过载。** Learner 以最低优先级轮询并受 systemd 资源限制；Trader 决策在事件后同步完成。目标机记录输入速率、峰值积压、最老事实龄期及 WAL 提交尾延迟。事实超龄时控制输入拒绝决策，序号缺口时市场降级并重同步。增险 Attempt 等待 Core WAL 异步持久回执，再复验账本、健康、授权与请求资源。纯撤单复用已持久化的准备记录并复验订单代际，减仓保留发送前持久化。预持久化保护计划复用与过载合并仍待接通，实机效果为 NotVerified。

**OperatingConstraintInfeasible。** 某乘子达到上限且其约束连续违反超过授权窗口数时，Learner 在快照资格置 `constraint_infeasible`，Trader 暂停普通增险，保护、核账与识别继续。恢复须在后续窗口重新取得组合资格（新的快照资格四项成立且无不可行标记）。

**持续校准监控。** 记录预热阶段、公共/自身证据覆盖、模型与快照身份、已完成证据窗口与乘子、发布年龄、快照资格四项与拒绝原因。Learner 停止时 Trader 继续账务与独立保护，只在快照仍有效时使用，不把过期快照伪装成新模型。

## 首次连接

### 0. 身份与环境

- [ ] 主机、网络出口/区域、账户资格符合 Binance 适用规定；451/403 等拒绝必须锁定，不通过代理/换域名规避。
- [ ] 记录本次 commit/binary hash、主机时钟、CPU/ABI、访问范围（public/read-only/authorized Real）、symbol、开始/结束时间。
- [ ] 公开检查阶段不设置交易凭据；所有输出脱敏，绝不保留 API secret、签名 URL 或私有 listenKey。
- [ ] 所有 REST 的响应与实际时间附 raw hash、来源、单位、接口版本、成功/缺失及有效性，不用文档样例替代真实响应。

### 1. 公开市场事实（无需账户密钥）

```sh
cargo build --locked --release -p exchange-connectors
BIN=target/release/exchange-connectors
$BIN --venue binance --environment live --symbol BTCUSDC query server-time --state-dir /tmp/mm-check
$BIN --venue binance --environment live --symbol BTCUSDC query instruments --state-dir /tmp/mm-check
$BIN --venue binance --environment live --symbol BTCUSDC query book --state-dir /tmp/mm-check
$BIN --venue binance --environment live --symbol BTCUSDC query mark --state-dir /tmp/mm-check
```

对实际输出逐项记录：

- [ ] `exchangeInfo` 恰好识别目标 `TRADING/PERPETUAL` USDC 线性产品，`PRICE_FILTER`、`LOT_SIZE`、`MIN_NOTIONAL`、支持的订单类型/TIF/价格限制/订单数和请求窗口都从**实际响应**读取；如果字段缺失，则阻断依赖该字段的动作。
- [ ] `serverTime` 与本机收发边界能够约束时钟偏差，交易所毫秒精度不当作精确单向网络延迟。
- [ ] 快照 `lastUpdateId` 与 depth 增量序列、`pu`、epoch 桥接严格连续；缺口使 Book 失效而不是静默接下去。BBO 来自有效订单簿，bookTicker 不覆盖缺口。
- [ ] `aggTrade` 与 `markPrice` 确实收到目标数据类型，记录连接来源和时间；不能因为订阅成功就声称后续标记完整。ordinary/RPI 相关数量字段保留正确语义。
- [ ] mark、index、reference、Funding 指标分别保存，资金费时间字段不解释为成交时间。
- [ ] 记录本机 `t_receive` 和解析/Book/观测时间差、连续数据的 P50/P95/P99/P99.9、缺口和覆盖。当前目标值属于工程目标，不是本次实测。
- [ ] 本次只读可用不表示自有 queue/fill、Cancel/ACK、账户费率、资金规模、盈利已验证。

### 2. 只读账户事实（必须另获合法账户读取授权）

- [ ] `commissionRate` 实际 `makerCommissionRate/takerCommissionRate`，记录获取及有效期；按实际有符号 Maker/Taker 费率计算净权益，并核对经营授权。不能假定历史宣传、测试夹具或静态配置费率。
- [ ] 账户 One-way、Single-Asset、Isolated、Auto-Add-Margin、杠杆和实际 bracket；与风险委托/交易能力合同一致。
- [ ] 账户/逐仓余额、实际已持有仓位、Margin、Funding/Income、实际费用资产；不同真实账务字段不能重复叠加。
- [ ] 全部普通、适用 Algo/条件活动订单与历史成交；缺失/分页/私有流延迟保留 Unknown，不能用空响应假定零仓位。
- [ ] 私有流能按当前 Binance 实际协议订阅、续期、接收、恢复；缺口触发新风险关闭和受控对账。
- [ ] 权限、请求预算/IP/账户订单计数/量化规则从真实范围确定；普通请求不得侵占撤单、查询和 dead-man 的保护余量。
- [ ] 无账户写权限时不得探测 `countdownCancelAll`、真实下单、撤单、改单或减仓。只读检查不证明这些写操作可用。
- [ ] 未来经用户批准 Real 时，委托需声明**绝对截止 T、终端处置 g、方向及明确授权的限制、已存在和在途订单共同可达敞口、经营授权及独立识别授权**；正常新风险必须合法 Post-only Maker，只读阶段记录实际账户模式和可见规则。终点后仅在处置授权范围内选择主动或被动减仓，保留残仓义务。
- [ ] 公共 Hawkes 的前瞻评分不能替代自身订单服务比例、激活延迟、成交与终态的实际识别；不允许用 Shadow 报价触达冒充真实 Fill。

- [ ] 实时预热启动和持续在线校准可观察；已持久化的参数、统计、水位及待成熟标签重启后恢复，缺口重新在线识别。记录前瞻评分、公共/自身覆盖、模型与快照身份；不以固定预热时长代替就绪。Shadow 不产生自身 Fill 证据，Real 识别另需独立授权及可执行风险保护。

### 3. Real 与故障保护独立验收（此处不授权）

用户另行明确批准账户、symbol、动作、资本授权/最大损失、经营授权、识别授权及明确的可选敞口限制与退出策略后，按本手册实施。主动减仓权限生效后，核验该账户的 reduceOnly、IOC 限价、拒单和部分成交核账。必须真实证据确认持续自身订单反馈进入执行律校准、更新模型和快照资格；另确认：交易所 countdownCancelAll 首单前激活、watchdog fenced 接管、主动 Cancel All 及适用条件单核验、私有成交与 UNKNOWN/WAL、实际残仓/费用/退出及安全重启。没有证据时不允许把 Shadow 提升为 Real。

watchdog 预检、状态检查和 WAL 分叉使用同一检查点书签读取逻辑。源检查点带有物理书签时，先认证锚定帧，再读取后继帧。预检和分叉的记录上限约束实际读取的记录数。两个 Learner 恢复已有消费状态时也须认证物理书签，即使当前水位等于书签序号。目标机仍须验证回收旧段后的完整接管和续读。

### 4. 验收记录

每项填写 `PASS / FAIL / NOT_RUN / UNIDENTIFIED`，附 commit SHA、实际 API 响应证据、receive 时间、数量/费率原始单位、模型与快照版本、错误报告、未覆盖情况与人工审核。**任何 NOT_RUN 不能写成通过；不要添加 CI、虚拟执行或模拟利润来补这个空缺。**

## Learner 发布与留存

模型生命周期要求公共学习和绝对的 `learner_directory`。`learner` 在同一进程运行两个工作器，各有自己的状态目录；配置生成器把公共工作器的目录默认设为 `learner_directory/public`。任一工作器失败结束 Learner 进程以便服务监督。WAL 留存取两个工作器已验证确认中的较低者：公共 Learner 保留包含其持久检查点帧的分段及其后继，首个候选前保留整份日志；控制 Learner 在 `retention-v3.json` 确认它已消费的水位。Trader 在 `core_checkpoint` 记录两处水位、允许回收的上限、保留分段数和 WAL 预算占用，回收保留最早有效检查点所在的分段。每个 Learner 写入留存确认时持有其状态目录的 `wal-retention.lock`。Trader 在读取并核验确认及执行分段留存操作期间持有所有已配置 Learner 的留存锁。任一锁尚未建立或不能立即取得时，该次检查点保留 WAL 分段。

公共 Learner 在检查点持久后写 `public-committed.json`，记录检查点身份、学习合同、WAL 切面和现任候选（含前瞻证据）。重启时从已验证检查点重建该发布。候选文件可能包含未晋升的挑战者，不构成晋升。评分前先认证新提交的 WAL 记录。控制 Learner 的检查点 `control-learner-v3.json.gz` 原子保存消费书签、触价增量、执行统计、待成熟 Markout、已完成窗口、乘子与已发布身份；恢复后继续从持久水位消费。

## 经营切换与当班核对

人工解除统一使用 `clear-halt` 的三个子命令。`compliance --state-dir DIR --sha256 SHA256` 核对被复核文件的精确摘要并封存该文件。`request-cooldown --config CONFIG --blocked-until-ms MS --note NOTE` 要求停机、取得 WAL 写锁并匹配已记录的冷却终点，合规停机文件存在时拒绝解除。`operator --config CONFIG --halt REASON --confirm-halt REASON --note NOTE` 仅允许解除 `external_algo_order` 或 `margin_call`，要求停机和重复确认原因，解除后重新核账。冷却及人工停机解除写入 Core WAL、Runlog 和告警。

值班按[动作权限与恢复](FINAL_SYSTEM_DESIGN.md#143-动作权限与恢复)依次处理保护、授权、账户或行情缺口、快照资格及经济排序。收到送达状态未知或迟到成交时冻结受影响的新增，查询原命令身份并补核真实成交、费用和残量。停止发单后持续跟踪全部未结义务。到 T 结束普通经营，到 T_g 核对处置状态，若仍未结清则记录残余敞口、通知当班责任人并核验独立处置权限。

事故记录包括触发原因与时间、事实及快照水位、涉及订单及请求身份、保留义务、保护返回、恢复证据和责任人。恢复前复核私有流及盘口覆盖、资金和订单、当前模型与快照、授权及请求额度。按[分阶段放行](MATHEMATICAL_ACCEPTANCE.md#分阶段放行)留存通过记录。

切换前留存累计真实 Maker 成交额、净财富、参考权益、风险触及、当前快照身份与未结义务。Shadow 按事件水位测量积压、P99/P99.9、完成决策数、选中/Unknown/拒绝比例与拒绝原因。识别订单单独标记。正式经营按授权期对账成交额、成本和退出后的累计净利润。

允许报价的执行服务须配置 `model_lifecycle` 和 `core.mandate.operating`（或仅识别时的 `identification`）。仅执行紧急保护的服务可单独运行。

`operating-report` 读取包含平仓关账切面的当前 Core 检查点，关账后的轮转检查点也保留该切面。开账早于 T，关账在 T 或之后发起。启用 Core 检查点时，新的关账切面触发下一次检查点写入。从 WAL 恢复出尚未入检查点的关账切面也会触发写入。报告从检查点内的成交、费用、Funding 和现金记录重算精确交易现金差，并输出两处 WAL 锚点、资本占用、决策和命令尝试计数。资本占用按 Core 应用时钟累积。有敞口的时间段缺少标记价、投影有缺口或现金差额不一致时拒绝输出。Maker 名义成交额按交易所标记统计，并单列识别单与非识别单。自成交双边归因仍待核验，合格 Maker 成交率为 NotVerified。

```sh
exchange-connectors --venue binance --environment live --symbol "$SYMBOL" \
  operating-report --checkpoint "$CORE_CHECKPOINT"
```

成交与现金按权威账本实际新增的身份计数，迟到费用按入账差额计入，重复通知不重复累计。当前账本每个交易所成交 ID 只能保存一条记录。有成交的报告会把自成交双边归因标记为证据不足，Maker 名义额仍需核验后才能用作经营资格证据。

源码已删除全量 Core WAL 归档搬移、重名处理及专用报告字段。新运行按已验证水位直接回收已封段。目标机切换前须完成关账、Trader、watchdog 和两个 Learner 恢复验收，现场已有数据按该验收结果释放。

报告列出两处 WAL 链与核账身份、期间去重成交、交易所标记的 Maker 名义额、10⁻¹⁸ 结算单位的精确交易现金变化及其重算、已入账成交费用与 Funding、其他交易现金、资本流计数、决策数与带命令的决策数。报告生成时核对请求合约和检查点的适配器绑定。费用和 Funding 使用实际入账金额。

# 实时运行、保护与恢复

`OperationalRates` 的 `decision_opportunities` 统计通过调度入口检查的机会，`decisions` 统计启动的求值，`superseded_snapshots` 统计被新快照替换的待处理任务。任务可跨窗口启动或完成，需结合测量窗口及样本数解读；经济准入另由求值结果记录。停止报告提供对应累计计数。

Shadow 首次调度 QVI 时创建后台线程，此后同一会话复用该线程。会话关闭时断开任务输入并等待运行中的求值退出。Shadow 快照、后台检查点及模型切换期间的历史记录共享相应 WAL 序号的只读账本状态。每次账本提交仍构造下一状态。每个会话保留一个运行中的求值和一份最新待处理快照，行情帧可以替换尚未开始的快照。诊断耗时记录后台求值时间；决策次数记录实际启动的任务数。仅在模型代际和状态序号仍匹配时，求值结果才更新当前复核时间或模型故障状态。

Shadow 决策日志的 `trigger` 记录触发求值的规范化帧来源。`source_epoch`、`source_sequence`、`source_receive_ns` 和 `source_evidence_hash` 与该帧的 WAL 记录对应。定时复核的 `trigger` 为 `timer`，上述来源字段为空。

暖恢复须核对统计身份、参数、未成熟标签和持久水位。Monitor 分别显示恢复结果、剩余预热原因、参数更新版本及其到达 QVI 的版本。决策覆盖率报告有效次数与合资格决策机会数，延迟分位报告测量窗口与样本数。缺少观测时显示 Unknown。Real 启动前完成旧发送者隔离、未决命令核账与版本授权。

**公开行情学习。** 首次参数由有界预热窗口产生。预热构建期间保留学习水位，构建完成后从该水位继续消费已提交证据。后续持续更新 Hawkes 参数，并在独立的后续观测上比较冻结候选与当前候选。候选证据记录区分预热拟合和增量参数、水位及更新次数。该候选目前尚未接入正式 ModelRelease，完整经济资格和实机表现仍为 NotVerified。

预热拟合从最后一个连续观测段计算切点的 Hawkes 记忆和最新协变量，在线评分和增量学习以该状态开始。窗口起点之前的激励未观测，按拟合窗口从静止开始的约定处理，不能据此认证完整历史记忆。时间缺失或交易所时间倒退会结束当前覆盖段。公共 Learner 检查点身份更新为 v5，先前身份的文件保留并拒绝恢复。

本手册规定最终运行流程。当前版本仍依赖 WAL 恢复，迁移前须保留恢复所需的 WAL。各项能力的交付范围见[实现状态](IMPLEMENTATION_STATUS.md)。

**启动与预热。** 核对构建身份、账户授权、时钟、合约规则、请求额度、逐仓单向 5× 设置与实际费率。读取当前持久状态，获取盘口快照并桥接增量，核对仓位、活动订单、未决意图和私有成交。Learner 恢复持久参数、必要条件状态、充分统计、水位及未成熟标签；以实时行情继续预热、初始化和校准，缺口或失效部分重新识别。就绪按同步、统计覆盖、前瞻误差、可执行风险和动作适用域判定，不以固定预热分钟数替代证据。公共 Shadow 无发送；公共条件候选须具有严格为正的已校准价值改善下界，仍须独立核对账户、执行和风险资格。有账户的 Shadow 评估执行与 Real 相同的 Maker 能力及授权方向检查，公共条件评估中的假设不能视作这些检查已通过。Real 自身参数未知时只允许独立授权且风险有界的真实识别。策略覆盖、事实新鲜度或授权不足时关闭相关新增风险。

**运行。** Trader 持续提交真实事实；Learner 按接收时间持续消费公共与自身订单真实增量、前瞻评分、校准参数并异步更新局部策略。未成交、撤改单、部分成交、迟到回报、Markout、费用及退出都进入学习。求解任务可合并，统计事实不可静默丢弃。监控资料包含水位差、积压、策略年龄、有效域、拒绝原因、逐笔复核、可达库存和未决义务。Shadow 硬禁发送；Real 使用独立授权、租约、watchdog 与交易所撤单保护。

**无回放恢复。** 原子提交当前账户/订单状态、去重水位与未决命令索引。发单前持久化唯一意图和命令身份。重启获取新租约并隔离旧发送者，逐个向交易所查询未决订单，按真实成交身份核销。针对断流窗口查询成交及费用，按去重身份补记缺失事实。请求结果不明时保持 UNKNOWN 并占资，禁止盲目重发。快照损坏或账户无法对齐时冻结增险，保留撤单与核账，报告未结义务。审计 WAL 保留持久性和完整性，不应用历史流重建策略或账户。

**到期和停止。** 固定 T 到达后撤除增险单，继续核对在途命令。后续在有效处置授权内可被动退出或使用 reduce-only Taker 减仓，期间继续计费并记录真实库存。处置授权到期遗留仓位须告警并移交。记录停机时的仓位、未决命令、成交水位和责任人。

[部署与运维入口](../deploy/README.md) · [首次连接](#首次连接) · [验收](MATHEMATICAL_ACCEPTANCE.md)

**主动减仓。** 记录触发原因、被动基准、预估深度成本、费用、价格边界和可能库存。生效前后均核对在途命令。部分成交或拒单后按真实余仓重新评价，未确认时继续占用减仓额度。模型不可用或保证金危险时立即冻结增险、撤单并核账；紧急主动处置仍须符合已授权的范围、可核验盘口和单向减仓条件。

**无回放事务边界。** 当前状态、去重身份、水位与未决意图使用同一原子持久提交（或有明确提交标记、可判定完整性的事务协议）；发送必须在该意图和资金义务持久化之后。崩溃于发送与 ACK 之间时先按唯一订单身份查询，不盲目重发。Learner 原子提交统计、消费水位、参数身份与待成熟标签，恢复只消费新事实；缺口重新核账或在线预热。日志哈希完整性与状态可恢复性是不同结论，归档缺失锚点明确报告 Unknown。现有依赖 WAL 恢复的路径迁移完成前不得删除其输入。 WAL 归档边界同时受所有已配置学习器的已验证消费水位约束，并包含生命周期学习器的重新过滤下界。

**公共候选评分。** 自身订单存续期间继续采集通过行情门控的公共事件，私有订单回报交由自身订单证据路径处理。真实成交对应的买卖方向通道缺失时，在线评分停止并记录原因，避免将遗漏事件计入有效评分。预热模型必须在留出数据上优于泊松基准，且时间重标定均值距 1 不超过两个正的标准误，候选记录该均值、标准误和样本数。预热后在线更新参数，冻结候选、现任参数和以训练期各通道事件数除以暴露时间得到的泊松基准，从冻结水位的共同 Hawkes 记忆和协变量状态出发，对相同后续观测进行评分。与冻结时刻并列的事件用于更新边界记忆，不计入前瞻似然，事件间重标定从后续完整间隔开始。晋升要求三方事件数和覆盖段一致、候选对数似然同时高于两个基准，且事件间补偿器均值距 1 不超过两个正的标准误。候选记录参数身份、训练及评分 WAL 水位和三方评分，以及总事件流的事件间补偿器均值和标准误。每段覆盖开始后的首个事件仅作为后续间隔的起点。交易所事件时间倒退会结束当前覆盖段，后续数据在新段中继续学习和评分。当时间戳并列或倒序使事件间隔无法确定时，重标定结果为 Unknown，候选不会晋升。恢复公共学习检查点时，重新检查预热候选的窗口与计划身份、训练和留出样本、留出似然及时间重标定，并要求已晋升在线候选的前瞻重标定证据存在、标准误为正且均值落在相同的两个标准误范围内，否则拒绝恢复。公共候选使用冻结时刻的条件记忆。公共候选目前尚未接入正式 ModelRelease，因此不能据此宣称正式发布资格。

**连续观测条件化。** 端点观测先确定所有可用分支的统一对数权重尺度，再逐项写入有界后验测度。被投影的权重上界与保留权重下界使用同一尺度，遗漏 posterior odds 由前者除以后者得到。尺度变换后的正权重若在浮点运算中下溢为零，以最小正浮点数作为该项遗漏权重上界并计入投影证书。该过程避免在分支容量限制之前保留完整展开结果，并以第二次计算端点似然换取较低的临时内存占用。可见坐标的高斯矩条件化同样直接写入有界测度。若该步骤因容量限制或似然下溢遗漏支持，转移记录未知的遗漏 odds，遗漏概率上界取 1。先前的支持投影经过可见坐标条件化后也按未知 odds 处理。高斯矩匹配本身仍缺少认证误差界。

公共候选版本 10 将在线训练的冻结种子参数、前瞻评分使用的冻结现任参数和泊松参数连同各自身份持久化。恢复时重新计算这些参数身份并检查泊松激励和协变量权重。公共检查点身份为 v7，旧合同的检查点会被拒绝，原文件会保留。

**持续校准监控。** 记录预热阶段、公共/自身证据覆盖、参数版本、前瞻评分、标签成熟度、最后消费水位与发布水位；记录拒绝/冻结原因和各动作资格。Learner 停止时 Trader 继续账务与独立保护，只在旧发布仍有有效域时使用，不把过期参数伪装成新模型。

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
- [ ] 未来经用户批准 Real 时，委托需声明**绝对截止 T、终端处置 g、方向及明确授权的限制、已存在和在途订单共同可达敞口及独立学习损失预算**；正常新风险必须合法 Post-only Maker，只读阶段记录实际账户模式和可见规则。终点后仅在处置授权范围内选择主动或被动减仓，保留残仓义务。
- [ ] 市场/Hawkes 与通知延迟的前瞻评分不能替代自身订单未成交/部分 Fill/主动取消删失、Fill 条件价格与全体库存/财富/资金风险的实际动作资格；不允许用 Shadow 报价触达冒充真实 Fill。

- [ ] 实时预热启动和持续在线校准可观察；已持久化的参数、统计、水位及待成熟标签重启后恢复，缺口重新在线识别。记录前瞻评分、公共/自身覆盖、参数与策略发布身份；不以固定预热时长代替就绪。Shadow 不产生自身 Fill 证据，Real 识别另需独立授权及可执行风险保护。

### 3. Real 与故障保护独立验收（此处不授权）

用户另行明确批准账户、symbol、动作、资本授权/最大损失、风险偏好及明确的可选敞口限制与退出策略后，按 [OPERATIONS.md](OPERATIONS.md) 实施。主动减仓权限生效后，核验该账户的 reduceOnly、IOC 限价、拒单和部分成交核账。必须真实证据确认持续自身订单反馈进入校准、更新模型和策略资格；另确认：交易所 countdownCancelAll 首单前激活、watchdog fenced 接管、主动 Cancel All 及适用条件单核验、私有成交与 UNKNOWN/WAL、实际残仓/费用/退出及安全重启。没有证据时不允许把 Shadow 提升为 Real。

### 4. 验收记录

每项填写 `PASS / FAIL / NOT_RUN / UNIDENTIFIED`，附 commit SHA、实际 API 响应证据、receive 时间、数量/费率原始单位、模型版本、错误报告、未覆盖情况与人工审核。**任何 NOT_RUN 不能写成通过；不要添加 CI、虚拟执行或模拟利润来补这个空缺。**
# Public learner committed publication

When public learning and model lifecycle are both configured, the learner
entry point runs both workers in the same process. Each requires its own state
directory and the lifecycle requires `learner_directory`. A worker failure
ends the learner process so that service supervision can report and restart it.
WAL retention observes the lower verified acknowledgement of the two workers.
The public learner retains the segment containing the earliest live candidate
or training seed cut and every later segment to support WAL ancestry checks.
Before the first candidate it retains the journal from the beginning. An
older retention record without this boundary stops public WAL archival until
the learner publishes a new checkpoint. This can increase retained disk usage.

The public learner writes `public-committed.json` after its checkpoint is durable.
It records the checkpoint identity, learner contract, checkpoint WAL cut, and
the incumbent candidate, including its prospective evidence when present. On
restart the learner reconstructs this publication from the validated checkpoint.
Candidate files may contain unpromoted challengers and do not establish promotion.
Before promoting an online challenger, the public learner verifies its seed,
training, and prospective-scoring cuts against the retained WAL chain. A missing
cut, sequence gap, or hash mismatch stops the worker and requires investigation
of the journal and learner checkpoint before restarting it. On restart the
incumbent's evidence cuts are also checked through the checkpoint cut before
the committed publication is reconstructed.
The committed publication is an input to future release integration and does
not itself qualify a model for production admission. A consumer must verify its
identity and WAL ancestry against the checkpoint and requested Trader cut.

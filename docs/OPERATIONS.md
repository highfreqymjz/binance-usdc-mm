# 实时运行、保护与恢复

本页记录操作与核账流程，目标数学及生产行为统一遵守[最终设计](FINAL_SYSTEM_DESIGN.md) §11–13。具体 CLI/服务操作须与已安装版本核对；源码基线和未完成事项见[实现状态](IMPLEMENTATION_STATUS.md)。现有依赖 WAL 的恢复尚未迁移前，不得删除其输入。

**启动与预热。** 核对构建身份、账户授权、时钟、合约规则、请求额度、逐仓单向 5× 设置与实际费率。读取当前持久状态，获取盘口快照并桥接增量，核对仓位、活动订单、未决意图和私有成交。Learner 恢复持久参数、充分统计、水位及未成熟标签，以实时行情继续初始化和校准。新控制快照消费链尚未接通，生产准入仍由旧经济求值器与 Core 发送复验共同约束。公共 Shadow 不发送。Real 自身参数未知时仅允许独立授权且风险有界的真实识别。策略覆盖、事实新鲜度或授权不足时关闭相关新增风险。

**运行。** Trader 持续提交真实事实，Learner 按接收时间消费公共与自身订单增量并维护校准和发布证据。配置模型生命周期时，Shadow 和 Real 通过生命周期目录中的 `economic-value-v3.sock` 调用独立 Learner。两个进程使用同版二进制，Trader 通过共同的 `mm` 组连接。请求携带已提交 WAL 切面、模型版本、决策时钟、支持域及观测摘要。Learner 重建交付观测并核对摘要，Trader 再复验结果。Learner 缺失、超时或所需切面超出它保留的范围时，记录求值拒绝。普通 Real 报价依赖该生命周期。未成交、撤改单、部分成交、迟到回报、Markout、费用和退出按各自身份留证。成熟自身订单标签进入生产预测的进度见[实现状态](IMPLEMENTATION_STATUS.md)。求解任务可合并，统计事实不可静默丢弃。监控包含水位差、积压、有效域、拒绝原因、逐笔复核、可达库存和未决义务。Shadow 禁止发送。Real 使用独立授权、租约、watchdog 与交易所撤单保护。

账户 Shadow 用交易所能力和真实账户事实评估与 Real 相同的订单前缀。其运行配置须指定 `account_observation`，REST transport 在驱动内限制为 GET，执行配置、交易租约和控制 socket 均禁止。公共 Shadow 仍要求禁用下单、撤单和减仓能力。

**无回放恢复。** 原子提交当前账户/订单状态、去重水位与未决命令索引。发单前持久化唯一意图和命令身份。重启获取新租约并隔离旧发送者，逐个向交易所查询未决订单，按真实成交身份核销。针对断流窗口查询成交及费用，按去重身份补记缺失事实。请求结果不明时保持 UNKNOWN 并占资，禁止盲目重发。快照损坏或账户无法对齐时冻结增险，保留撤单与核账，报告未结义务。当前格式 WAL 和检查点共同恢复已提交事实及未结义务。Learner 从已提交检查点及消费水位继续处理必要增量。

**到期和停止。** 固定 T 到达后撤除增险单，继续核对在途命令。后续在有效处置授权内可被动退出或使用 reduce-only Taker 减仓，期间继续计费并记录真实库存。处置授权到期遗留仓位须告警并移交。记录停机时的仓位、未决命令、成交水位和责任人。

[部署与运维入口](../deploy/README.md) · [首次连接](#首次连接) · [验收](MATHEMATICAL_ACCEPTANCE.md)

**主动减仓。** 记录触发原因、被动基准、预估深度成本、费用、价格边界和可能库存。生效前后均核对在途命令。部分成交或拒单后按真实余仓重新评价，未确认时继续占用减仓额度。模型不可用或保证金危险时立即冻结增险、撤单并核账；紧急主动处置仍须符合已授权的范围、可核验盘口和单向减仓条件。

**无回放事务边界。** 当前状态、去重身份、水位与未决意图使用同一原子持久提交（或有明确提交标记、可判定完整性的事务协议）；发送必须在该意图和资金义务持久化之后。崩溃于发送与 ACK 之间时先按唯一订单身份查询，不盲目重发。Learner 原子提交统计、消费水位、参数身份与待成熟标签，恢复只消费新事实；缺口重新核账或在线预热。公共 Learner 读到已提交的盘口失效记录时立即关闭当前覆盖段并结算最后一段有效的递推统计。后续评分仅在形成新的接收记忆后启动，盘口失效至新覆盖之间的时段不计入静默暴露。日志哈希完整性与状态可恢复性是不同结论，归档缺失锚点明确报告 Unknown。归档前核对 Core 检查点覆盖、所有已配置学习器的已验证消费水位，以及仍需查验的 WAL 事实和发布锚点。

事故证据按已封口的快照及后续窗口成对归档，`mm incidents` 报告活动占用。归档后的证据仍占用现场磁盘。停机和恢复时继续核对待入账成交、终态与在途命令，订单终态须和权威账本一致后才计为已结清。WAL 留存水位按消费者报告，仍依赖训练或恢复锚点的消费者限制前缀归档。在途公共构建的留存水位在应答持久化且固定输入清除后释放。见[事故归档与配额](../deploy/README.md#归档已封口事故)。

**聚合成交时钟。** 原始单调采样缺失、与排序接收时间不同或接收时间未严格递增时，Trader 暂停连续联合后验并保留权威收据。运维在 WAL 中核对 `ModelUnavailable` 及 `EvidenceApplied`。`read_batch` 为单次工作量上限，`WouldBlock` 为本地读空信号。生产批次概率需要独立认证的覆盖边界。

**公共候选评分。** 公共 Learner 由实际收据读取原生聚合成交标记，数量以整数 lot 保存。窗口身份为 `public-runs-v3`。 新覆盖段的首份有效收据用于初始化已观察协变量与事件记忆。该收据的标记不计入该段的连续时间似然。 修剪滚动窗口时，保存截点上最近一次已知的盘口失衡供预热拟合使用。当前检查点根据已提交的排序接收时间验证窗口，并校验存在的原生标记和排序前时钟采样。旧收据的采样缺失随恢复保留。只保存双边成交汇总的检查点需留档，按持久水位与证据迁移流程核对后切换。自身订单存续期间继续采集通过行情门控的公共事件，私有订单回报交由自身订单证据路径处理。真实成交对应的买卖方向通道缺失时，在线评分停止并记录原因，避免将遗漏事件计入有效评分。预热模型必须在留出数据上优于泊松基准，且时间重标定均值距 1 不超过两个正的标准误，候选记录该均值、标准误和样本数。预热后在线更新基线、激励参数和已声明标记律的类别/几何尾部参数，冻结候选、现任参数和以估计器已应用区间内各通道事件数除以同一暴露时长得到的泊松基准，从冻结水位的共同 Hawkes 记忆和协变量状态出发，对相同后续观测进行评分。在线候选似然包括事件强度、补偿器及支持域内的标记概率。标记参数初值以已拟合分布作为一个伪观测，在线只更新固定支持的离散类别概率和几何尾部成功率，未建模标记不会自动扩展支持域，也不会进入可晋升的有效分数。与冻结时刻并列的事件用于更新边界记忆，不计入前瞻似然，事件间重标定从后续完整间隔开始。晋升要求三方事件数和覆盖段一致、候选对数似然同时高于两个基准，且事件间补偿器均值距 1 不超过两个正的标准误。候选记录参数身份、训练及评分 WAL 水位和三方评分，以及总事件流的事件间补偿器均值和标准误。预热连续留出评分在同一次遍历中计算 Hawkes 似然、常强度泊松参照及重标定样本，两种模型共用同一标记概率。重标定只计入左右两端事件均已观测的完整间隔。模型使用的接收时间倒退会结束当前覆盖段，后续数据在新段中继续学习和评分。当时间戳并列或倒序使事件间隔无法确定时，重标定结果为 Unknown，候选不会晋升。恢复公共学习检查点时，重新检查预热候选的窗口与计划身份、训练和留出样本、留出似然及时间重标定，并要求已晋升在线候选的前瞻重标定证据存在、标准误为正且均值落在相同的两个标准误范围内，否则拒绝恢复。公共候选使用冻结时刻的条件记忆。生命周期构建读取公共 Learner 已提交的现任候选，使用其冻结参数及公共组件资格。候选未就绪或证据晚于请求切面时，本轮构建拒绝。Trader 累计至少 `minimum_records` 条新接收记录后才可再次请求。目标机冷启动这一流程的验收状态为 `NotVerified`。

**连续观测条件化。** 端点观测先确定所有可用分支的统一对数权重尺度，再逐项写入有界后验测度。被投影的权重上界与保留权重下界使用同一尺度，遗漏 posterior odds 由前者除以后者得到。尺度变换后的正权重若在浮点运算中下溢为零，以最小正浮点数作为该项遗漏权重上界并计入投影证书。该过程避免在分支容量限制之前保留完整展开结果，并以第二次计算端点似然换取较低的临时内存占用。可见坐标的高斯矩条件化同样直接写入有界测度。若该步骤因容量限制或似然下溢遗漏支持，转移记录未知的遗漏 odds，遗漏概率上界取 1。先前的支持投影经过可见坐标条件化后也按未知 odds 处理。高斯矩匹配本身仍缺少认证误差界。

公共候选版本 14 将在线训练的冻结种子参数、前瞻评分使用的冻结现任参数和泊松参数连同各自身份持久化。恢复时重新计算参数身份并核对种子与候选的标记支持。公共 Learner 只接受带候选摘要、WAL 切面和物理书签的当前检查点。旧检查点及旧书签会被拒绝，须从当前格式检查点恢复或重新建立学习状态后再启动。生命周期构建核验已提交公共检查点与请求书签之间的连续 WAL 链，并在缺少锚点时拒绝构建。归档保留活动检查点与在途请求所需的分段，直至应答持久化。

链核验只解析帧的连接字段，复用有界缓冲读取并计算完整帧哈希。归档确认同样要求实际的连续后继。归档保留活动检查点及在途请求需要的分段。生命周期 Learner 将每个在途构建的公共发布输入保存在实例目录的 `learner-fit-public-input.json`，与确切请求身份关联。该请求重启后复用已选候选，即使独立 Learner 已晋升新候选。归档在应答持久化前保留请求和公共检查点之间的证据链。应答提交后清理在途输入。

**估值诊断。** 根候选由同一续行输出期望财富和预测 Maker 成交额，风险在有可用区间时报告。当前出现未解决的续行质量或首达误差时，估值缺少增险所需的完整价值界。处置截止时尚有未决尾部，记录拒绝及相关订单义务。

Shadow 决策通过有界 `runlog` 异步写入阻断、候选区间、WAL 切面和续策摘要。完整所选续策图随经济应答交给 Trader 校验。范围超限的日志条目标记 `diagnostic_oversize`，观察报告中的 `runlog_dropped_records` 记录本窗口日志队列丢弃数。历史 `decisions/` 目录按原运行身份完成证据交接后，可移出实例目录。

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

The model lifecycle requires public learning and an absolute
`learner_directory`. The Learner entry point runs both workers in the same
process. Each has its own state directory. The configuration generator defaults
the public worker state to `learner_directory/public`. Both the generator and
the Rust configuration validator check the shared observation contract. A
worker failure ends the Learner process for service supervision.
WAL retention observes the lower verified acknowledgement of the two workers.
The public learner retains the segment containing its durable checkpoint
frame and the subsequent segments. Before its first candidate it retains
the journal from the beginning. An unanswered lifecycle build also retains
the segment containing the earlier of its pinned public checkpoint and its
request frame. An unanswered build pinned in the old format retains the
original training or seed frame and its successors until it is answered.
In `core_checkpoint`, compare `public_learner_through`,
`lifecycle_learner_through` and `pending_release_through` to identify the
smallest inclusive consumer watermark. A configured worker without a usable
cut reports zero. `archive_through` includes the oldest retained Core
checkpoint and appears when the required number of checkpoints carries current
learning anchors. Trader verifies that the durable learning watermark and
pending labels match the checkpoint cut before writing the anchor. On restart,
Trader checks the WAL suffix and the pending labels at the store's durable
cursor. Checkpoints predating learning anchors still require the original WAL.
A verification failure logs the reason in `core_checkpoint_failed` and uses
zero as the consumer limit for that checkpoint. The same record shows
`first_retained_sequence`, `retained_sealed_segments` and
`wal_budget_used_bytes` to track the retained suffix and its effect on the
Core budget. The byte count includes Core checkpoint files. Trader and
Learner serialize archival and build-pin registration with a file lock.
If Trader cannot take the lock immediately, that checkpoint skips archival.

The public learner writes `public-committed.json` after its checkpoint is durable.
It records the checkpoint identity, learner contract, checkpoint WAL cut, and
the incumbent candidate, including its prospective evidence when present. On
restart the learner reconstructs this publication from the validated checkpoint.
Candidate files may contain unpromoted challengers and do not establish promotion.
During scoring the learner authenticates new committed WAL records before
using them. Promotion uses this verified chain. On restart the public learner
checks the candidate digest and authenticates the checkpoint frame before
reconstructing the publication. A checkpoint predating the digest still
requires its candidate and seed frames and the continuous chain through the
checkpoint. The lifecycle learner checks the publication digest and the
observation contract. It authenticates the earlier of the durable publication
frame and the exact Trader request frame, then verifies the continuous chain,
hash and physical bookmark at the other cut. Missing frames, gaps or a
mismatch prevent the release. The release calibration binds the
candidate and the release window under one evidence identity. Public component
qualification uses the candidate's own score, covered seconds and split. The
release still requires execution, numerical and risk admission.

自动换模配置须指定独立 Learner 的目录。升级配置中的
`catch_up_records` 和 `history_records` 已删除。Trader 在已提交
WAL 序号、链哈希和观测时钟均一致时安装 Learner 的候选。落后时状态会
记录候选与当前 WAL 水位，后续结果由 Learner 处理新增记录后发布。

## 经济策略切换与当班核对

新路径过载时先取消过时经济求值，限速 Learner，保留权威事实及保护优先级。记录输入速率、峰值积压、最老事实年龄及 WAL 回执尾延迟。事实超龄时冻结相关增险，出现序号缺口时重同步。普通命令等待持久化时继续处理真实事实，回执后重新检查授权及状态。保护计划身份、待处理取消、接管围栏与恢复结果均纳入事故记录。保护计划复用须先通过崩溃和接管验收。

收到 OperatingConstraintInfeasible 时暂停普通增险并保留相应组合证据，继续保护、核账及统计。恢复须通过新的组合资格。真实识别仅在独立预算、期限和退出条件持续有效时运行。参考流失效时记录其龄期和覆盖，复验 BTCUSDC 基础模型后继续或降级。

新控制上线后，值班按[动作权限与恢复](FINAL_SYSTEM_DESIGN.md#143-动作权限与恢复)依次处理保护、授权、账户或行情缺口、组合资格及经济快照。收到送达状态未知或迟到成交时冻结受影响的新增，查询原命令身份并补核真实成交、费用和残量。停止发单后持续跟踪全部未结义务。到 T 结束普通经营，到 T_g 核对处置状态，若仍未结清则记录残余敞口、通知当班责任人并核验独立处置权限。

事故记录包括触发原因与时间、事实及快照水位、涉及订单及请求身份、保留义务、保护返回、恢复证据和责任人。恢复前复核私有流及盘口覆盖、资金和订单、当前快照和授权，以及请求额度。按[分阶段放行](MATHEMATICAL_ACCEPTANCE.md#分阶段放行)留存通过记录。

切换前留存累计真实 Maker 成交额、净财富、参考权益、风险触及、当前分支承诺与未结义务。东京 Shadow 按事件水位测量积压、P99/P99.9、候选三分量、有效策略比例与 Unknown 原因。策略不可行时记录原因并执行授权保护。识别订单单独标记。正式经营按授权期对账成交额、成本和退出后的累计净利润。

允许报价的执行服务须配置 `model_lifecycle`，以便 Trader 向独立 Learner 提交经济求值请求。仅执行紧急保护的服务可单独运行。

`operating-report` 可按同一账户、合约及经营授权下的两条已提交平仓核账记录读取 Core WAL。起点须早于 T，终点核账须在 T 或之后发起。为两处切面选用实际 WAL 序号。以 `authorized_opening` 核对所选起点是否匹配 Core 首次固定经营起点的核账切面。如果模型在开账后安装，报表可从 T 前的提交记录取得获批处置期限。处置范围改变时，报表保留账面结果并标记对应的期限证据。`fills_without_proved_operating_time` 统计无法用当前时钟证据证明在起止核账之间发生的已入账成交。该计数非零时，未决证据中列出 `execution_time_attribution_for_booked_profit`。报告使用成交现金、费用、Funding 和其他交易现金重算两处账本的交易现金差，并核对新增成交、现金及资本流身份计数。其他交易现金在报告中单列，出现时标记 `other_trading_cash_attribution_for_booked_profit`。授权可在 `economic_limits.off_ledger_cash` 提供 `lower_atoms` 和 `upper_atoms`。区间按合约结算 atoms 表示从授权起点至处置结束的账外奖励减经营成本，授权来源应覆盖这些金额及其期间。已入账项目从区间中排除。根动作利润诊断及 `operating-report` 使用该区间，缺少账外金额时保留未决证据。解读调整后利润差额时，按授权证据核对账外金额期间与实际入账情况。价值准备度检查授权起点和完整利润界。普通 Post 和 Amend 的发送复检仍返回 `net profit from the authorization start through disposal has no qualified lower bound`。

```sh
exchange-connectors --venue binance --environment live --symbol "$SYMBOL" \
  operating-report --wal "$CORE_WAL" \
  --opening-sequence "$OPENING_SEQUENCE" --closing-sequence "$CLOSING_SEQUENCE"
```

前段 WAL 已归档时，报告可从经营起点之前的可验证检查点开始读取。如果没有覆盖所选范围的检查点，报告从创世段沿 `archive/` 中的原始分段核验到关账。使用 `--audit-archive "$AUDIT_DIRECTORY"` 可以直接读取独立档案。报告从创世段读取所选范围，并在同一条读取链上认证独立档案与保留 WAL 的接缝。若关账早于接缝，读取器继续核验到第一条保留记录再出具报告。报告还须找到与该账户绑定的实盘私有观测。

设置 `operating_start_not_before_ns` 的实例自动保留 Core 原始归档，并跳过外部压缩钩子。停止持有生产 Core WAL 的写者后，可把已封存的原始分段交接到预先建立的独立审计目录。

```sh
exchange-connectors --venue binance --environment live --symbol "$SYMBOL" \
  handoff-core-audit --config "$CONFIG" --audit-archive "$AUDIT_DIRECTORY"
```

命令持有 Core WAL 写者锁，核对同名副本，持久化目录并认证首条保留记录。显式使用 `--release-local-copies` 时，还会核验配置要求数量的当前检查点、各 Learner 及在途发布的留存水位，并从这些检查点分别核对持久学习水位和待成熟标签，再释放本机原始归档副本。独立审计数据和目录占用计入相应存储预算。目标机上的实际交接、恢复和释放仍为 NotVerified。

报告列出两处 WAL 链与核账身份、期间去重成交、交易所标记且时间可归属的 Maker 名义额、可能符合资格的名义额上界、10⁻¹⁸ 结算单位的精确账面利润及其 atoms 区间、已入账成交费用与 Funding、授权利润和损失参数，以及两个切面的已消耗亏损。起点匹配授权且授权设定利润下限时，`booked_profit_margin_18` 给出账面利润相对下限的差额，单位为 10⁻¹⁸ 结算单位。`identification_orders` 使用成交关联的订单身份与已尝试的识别挂单归集识别成交和 Maker 名义额。曾尝试改单且缺少成交代际证据时单独计数，归属列为未决。已消耗亏损可能包含起点前的损失。经营授权起点绑定、外部对手方资格、未入账成本和奖励以及截止前结清证据按报告中的 `unresolved_evidence` 核对。跨重启或时钟不连续时，报告保留按 WAL 切面核对的现金流，记录时钟与处置时限的证据缺口。此时 Maker 名义额上界涵盖期间所有可能为 Maker 的已入账成交。账户、合约、授权、适配器绑定或账务单位变更会拒绝归集。费率或交易规则换版时，只要上述身份与账务口径一致，报告继续按实际入账的费用和 Funding 核算，并分别给出开账的 `identity.rules_version` 与关账的 `closing_rules_version`。规则变更使原有处置范围失去模型证据时，报告保留账面结果，并将处置范围和按时结清资格列为未决。

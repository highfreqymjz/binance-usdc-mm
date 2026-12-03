# 实时运行、保护与恢复

系统清理和迁移边界见[迁移清单](FINAL_SYSTEM_DESIGN.md#164-迁移与旧消费者删除)。本文件只规定运行、保护和恢复操作。

值班以[最终设计](FINAL_SYSTEM_DESIGN.md)、[同版验收](FINAL_SYSTEM_DESIGN.md#17-唯一数学与生产验收)和已安装发布为准。恢复及历史账务依赖的 WAL 按实际水位保存。

**启动与预热。** 核对构建与授权、账户模式、费率、持仓、活动订单及在途命令。桥接深度快照并核验私有回报覆盖。在同一切面恢复 Core 和 Trader 学习状态。事实缺口限制相关动作，独立保护及核账继续运行。

**报价。** 普通 Maker 在合法域内比较 Wait、Keep、Post、Cancel 与 Amend，并按实际余量与订单代际生成差量。工作订单机会和未决责任随复核保留。最新接管进度见[实现状态](IMPLEMENTATION_STATUS.md)。

Trader 消费 Core 已提交的唯一事件增量。后台使用不可变切面拟合和求解，事件侧按身份、授权、适用域与水位安装完整结果。运行中核对模型/控制版本、状态年龄及 writer/driver gap。

**恢复与核账。** 原子提交当前账户/订单状态、去重水位与未决命令索引。发单前持久化唯一意图和命令身份。重启获取新租约并隔离旧发送者，逐个向交易所查询未决订单，按真实成交身份核销。针对断流窗口查询成交及费用，按去重身份补记缺失事实。请求结果不明时保持 UNKNOWN 并占资，禁止盲目重发。快照损坏或账户无法对齐时冻结增险，保留撤单与核账，报告未结义务。当前格式 WAL 和检查点共同恢复已提交事实及未结义务。

**到期和停止。** 固定 T 到达后撤除增险单，继续核对在途命令。后续在有效处置授权内可被动退出或使用 reduce-only Taker 减仓，期间继续计费并记录真实库存。处置授权到期遗留仓位须告警并移交。记录停机时的仓位、未决命令、成交水位和责任人。

[部署与运维入口](../deploy/README.md) · [首次连接](#首次连接) · [验收](FINAL_SYSTEM_DESIGN.md#17-唯一数学与生产验收)

**主动减仓。** 记录触发原因、被动基准、预估深度成本、费用、价格边界和可能库存。生效前后均核对在途命令。部分成交或拒单后按真实余仓重新评价，未确认时继续占用减仓额度。模型不可用或保证金危险时立即冻结增险、撤单并核账；紧急主动处置仍须符合已授权的范围、可核验盘口和单向减仓条件。

学习参数、记忆、未成熟标签及已消费水位一并核验；检查点后只消费必要恢复后缀。未知回报按持久命令身份查询。

在有界 Runlog 中查看 `category=fault`，用 `wal_seq` 关联权威事实、保护动作和恢复结果。Runlog 启动失败或事故诊断不完整时查看服务 stderr 和已配置告警端的 `incident_diagnostics`。交易保护仍由权威持久化、磁盘预算、核账和独立 watchdog 决定。停机和恢复时继续核对待入账成交、终态与在途命令，订单终态须和权威账本一致后才计为已结清。WAL 留存只由 Core 检查点决定：`core_checkpoint` 记录 `reclaim_through`、`first_retained_sequence`、`retained_sealed_segments` 和 `wal_budget_used_bytes`。见[故障记录](../deploy/README.md#故障记录)。

公共覆盖缺口使依赖该流的特征失效。核对序列桥接、恢复切面、记忆遗漏误差及其来源，并区分合法等待、模型缺口与处理阻塞。

执行律消费实际 Attempt、ACK、拒绝、生效、成交和终态。私有曝光及同一终点的数量与价格反馈进入候选评分。

决策日志记录输入与模型版本、候选与选择、无机会、事实失效、缺口和拒绝原因。快照安装、接受请求和实际成交分开计数。

**背压与过载。** 核对输入速率、峰值积压、最老观测、后台时长、持久回执、续租余量和保护发送尾延迟。背景计算按版本合并，真实事实按序消费。CPU 调度延迟与内存不足分别诊断。

**持续校准监控。** 记录预热阶段、公共/自身证据覆盖、模型与快照身份、已完成证据窗口与乘子、发布年龄及逐动作拒绝原因。快照过期或模型失效时停止新增普通经济报价，仍按当前账户、订单义务、交易所规则、资金授权及独立保护判断已有挂单是否需撤销。账务、独立保护与死手开关按各自条件继续运行。

## 连续做市运行与放行

普通服务必须使用最新已批准的完整 K0–K9 release；源码/数学与现场验收分别记录。运行期间每个相关事件触发当前经济重估，已有订单与空侧补单优先，不等待后台全库存解；部分成交重估余单而非自动撤销。参数/参考快照只在实际依赖适用时复用，不能靠延长 freshness 掩盖失效。前台权威事实、租约、保护和发送持久屏障不让位于学习/求解。

值班按 [数学及高频验收](FINAL_SYSTEM_DESIGN.md#持续高频经营验收408独立于数学正确性) 记录真实事件与决策频率、计算分段、发送生效界、双侧确认在簿时间、全部空档原因、fill-to-refill、单位净收益及周转。普通决策 P99≤5ms 是待验收工程 SLO，非交易触发阈值。长期正机会却无法补单属于性能失败；真实无机会允许等待；模型/资源阻塞不得记为经济无机会。实际账户费用、Funding、未结责任不省略。

主机 CPU 积分/steal、内存及磁盘分别核验；有界后台合并任务，停止非必要 profiler/日志，不能持续耗尽额度。仅在维护者批准且完成源码/数学合同后进行现场；禁止为取证强制发送。保留已有保护授权和独立 Watchdog。

## 交易限制恢复

按账户、适用合约和限制类型记录最近的权威锁定证据、查询范围与提交水位。重启或发送者交接时，恢复尚未解除的限制。`plannedRecoverTime` 用于安排复查；恢复请求须有较锁定证据更新、覆盖同一作用域且按接口语义足以证明限制已解除的认证结果。范围不全、超时或无法解释的缺项保留待核状态。合约解锁后还要核对适用的账户级限制。重新核账未决命令、订单、额度和授权，通过已有发送围栏后，才恢复受影响的动作。保护与撤单逐项遵守交易所当前允许的命令。验收覆盖锁定后重启、预计时间已过仍锁定、仅合约解锁及全部适用限制解除四种情形。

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
$BIN --venue binance --environment live --symbol "$SYMBOL" query server-time --state-dir /tmp/mm-check
$BIN --venue binance --environment live --symbol "$SYMBOL" query instruments --state-dir /tmp/mm-check
$BIN --venue binance --environment live --symbol "$SYMBOL" query book --state-dir /tmp/mm-check
$BIN --venue binance --environment live --symbol "$SYMBOL" query mark --state-dir /tmp/mm-check
```

对实际输出逐项记录：

- [ ] `exchangeInfo` 恰好识别目标 `TRADING/PERPETUAL` 以 USDT 或 USDC 报价且同币种结算的线性永续，`PRICE_FILTER`、`LOT_SIZE`、`MIN_NOTIONAL`、支持的订单类型/TIF/价格限制/订单数和请求窗口都从**实际响应**读取；如果字段缺失，则阻断依赖该字段的动作。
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
- [ ] 未来经用户批准 Real 时，委托需声明**绝对截止 T、终端处置 g、方向及明确授权的限制、已存在和在途订单共同可达敞口、经营授权**；正常新风险必须合法 Post-only Maker，只读阶段记录实际账户模式和可见规则。终点后仅在处置授权范围内选择主动或被动减仓，保留残仓义务。
- [ ] 公共 Hawkes 的前瞻评分不能替代自身订单服务比例、激活延迟、成交与终态的实际识别。触价与真实 Fill 分开记录。

- [ ] 实时预热启动和持续在线校准可观察；已持久化的参数、统计、水位及待成熟标签重启后恢复，缺口重新在线识别。记录前瞻评分、公共/自身覆盖、模型与快照身份；不以固定预热时长代替就绪。

### 3. Real 与故障保护独立验收（此处不授权）

用户另行明确批准账户、symbol、动作、资本授权/最大损失、经营授权及明确的可选敞口限制与退出策略后，按本手册实施。主动减仓权限生效后，核验该账户的 reduceOnly、IOC 限价、拒单和部分成交核账。必须真实证据确认最小自身执行反馈进入执行律校准（不训练交易策略、无固定样本门）、在候选排序之前更新真实预测；另确认：交易所 countdownCancelAll 首单前激活、watchdog fenced 接管、主动 Cancel All 及适用条件单核验、私有成交与 UNKNOWN/WAL、实际残仓/费用/退出及安全重启。缺少授权或证据时，保持恢复或保护状态。

watchdog 预检、状态检查和 WAL 分叉使用同一检查点书签读取逻辑。源检查点带有物理书签时，先认证锚定帧，再读取后继帧。预检和分叉的记录上限约束实际读取的记录数。Trader 恢复学习水位时同样认证物理书签，即使当前水位等于书签序号。目标机仍须验证回收旧段后的完整接管和续读。

### 4. 验收记录

每项记录 PASS / FAIL / NotVerified、版本、时间窗、原始证据与未覆盖情况。

## 学习统计的持久化

持久化核对 Core 检查点与同切面的 Trader 学习状态、链哈希、参数与标签水位。重启先认证检查点，然后消费可核对的必要 WAL 后缀。统计缺口按来源与时间段显式标识。丢失恢复证据时保留真实账务、已用额度和在途义务，按账户事实核对。每条成交和迟到费用按身份仅入账一次。

**接管与交还后的学习状态。** Watchdog 分叉应急账本时从主账本最新 Core 检查点 C 之后开始（应急 WAL 首条记录为 C+1，并在分叉头 H 写一份自己的 Core 检查点）；应急进程不学习、不写学习检查点，并按自己的检查点保留数回收应急 WAL。交还把应急账本提升为主 WAL 后，Trader 启动时按以下顺序恢复学习状态，并在生命周期状态的 `learning` 段写明结果：

1. 连续恢复：账本上仍有学习检查点同切面 L 的 Core 检查点，且 L 之后的记录都在。统计从 L 逐条观察到账本头，包括应急期间的成交、撤单、费用与两次 `Restart`。`continued_from = L`，`unobserved` 为空。
2. 带缺口续接：L 之后的记录或 L 处的 Core 状态已不在账本上。统计从 L 的检查点接到账本上最早的、晚于 L 的 Core 检查点 G，再逐条观察到账本头。`unobserved = {after: L, through: G, saved_cut_authenticated, reason}`；保留的 WAL 仍含 L+1 这条记录时（交还后它常是账本首条记录），用它携带的前驱链哈希认证 L（`saved_cut_authenticated = true`），否则该检查点只凭部署身份和与 Core 已验证切面、计数不矛盾被接受（`false`）。账本在 L 处另有一条链（L 处的 Core 检查点或 L+1 记录的前驱哈希与学习检查点不符）时不续接，落入第 3 种结果。L+1..G 的记录不进入统计，L 时仍未成熟的标签按重启处理：未到期 markout 记为 unavailable，在途命令、未终结订单曝光、队列代际、未平库存片段和未结束经营窗口均按中断删失，不记零成交、拒单或确认延迟。
3. 没有可续接的学习检查点（文件缺失、身份或版本不符、内容与 Core 已验证切面矛盾）：从账本保留的 WAL 重建，重建也失败才在账本头空起步。WAL 从第一条记录起完整保留时（新实例、新 WAL）重建含全部历史，不算丢失；WAL 已有回收或空起步时 `history_lost` 写明原因，这份统计及其后写出的学习检查点带 `statistics_began_without_history` 标记。此时 `control-learner.json` 的 `execution_law_withheld` 列出统计少于已安装模型执行证据的计数，已安装且切面已验证的模型在原地切换（市场记忆基不变）时沿用其执行律，直到统计不少于它；模型需退役重装或没有已安装模型时，按现有统计在当前切面如实出律。

学习检查点不做跨版本兼容：其他版本的检查点被拒读并走第 3 种结果；四个命令结果计数不落盘，每次成形后由 Core 保留的命令重数。

交还操作须满足（主机脚本不在仓库内，按此核对）：

- 保留实例状态目录下的 `trader-learning-v3.json.gz`，不随旧主 WAL 一起删除或移走。删除它即落入第 3 种结果。
- 提升应急账本时保留旧主账本的 Core 检查点文件（`core.wal.ckpt*`，与提升后的检查点同名规则、同目录）。应急 WAL 尚未回收分叉前缀时，其首条记录紧接检查点 C，Trader 可用 C 的状态做第 1 种连续恢复；这些旧检查点不被 Core 选作恢复起点（有更新的应急检查点），下一次 Core 检查点完成时按保留数清除。
- 接管后尽早交还。应急进程写满保留数的检查点后会回收更早的 WAL，分叉前缀和应急初期记录随之不可读，只能得到第 2 种结果；缺口内的账务事实仍在 Core 账本和检查点里，只是学习统计无法逐条观察。
- 启动后核对 `learning.continued_from`、`learning.unobserved`、`learning.history_lost` 与 `execution_law_withheld`，并确认随后写出的学习检查点落在当前账本的切面上（Trader 在第 2、3 种结果后会立即请求一次检查点）。

命令结果计数由权威保留事实对账：统计每次成形后（上述任一种结果，以及运行中重新成形），第一次后台求解按命令身份把 Core 状态保留的全部已发送 Post/Amend 命令重数一遍，得到已回答 Post 数、拒单数、已回答 Amend 数与交易所终止数，统计取其差额，此后只按记录增量变化；放弃（结果未知）和未回答的命令不进入任何试验数。`learning.commands` 与 `control-learner.json` 的 `command_reconciliation` 写明对账切面、对账前后计数、保留命令的状态分布、各操作带回答时刻的确认样本数和队列代际数。Core 状态不保留回答的接收时刻、挂单曝光时长和队列前方量：确认延迟分布和队列服务份额只来自学习检查点与仍保留的 WAL 记录，两者都没有时保持 Unknown，Post 无法估值。已有命令历史但时刻证据丢失、或全新账户从未发过命令时都会如此；系统不以任何替代数值补位，如何取得第一条命令时刻证据须由合同决定（见 #409）。

运行中观察失败不再清空统计：后台线程重读学习检查点，在该检查点是本写者保留的 Core 检查点切面或近期链切面时，从它接到当前账本头，失败记录所在的区间记入 `unobserved`；无法认证时才空起步并写 `history_lost`。

## 经营切换与当班核对

人工解除统一使用 `clear-halt` 的三个子命令。`compliance --state-dir DIR --sha256 SHA256` 核对被复核文件的精确摘要并封存该文件。`request-cooldown --config CONFIG --blocked-until-ms MS --note NOTE` 要求停机、取得 WAL 写锁并匹配已记录的冷却终点，合规停机文件存在时拒绝解除。`operator --config CONFIG --halt REASON --confirm-halt REASON --note NOTE` 仅允许解除 `external_algo_order` 或 `margin_call`，要求停机和重复确认原因，解除后重新核账。冷却及人工停机解除写入 Core WAL、Runlog 和告警。

值班按[动作权限与恢复](FINAL_SYSTEM_DESIGN.md)依次处理保护、授权、账户或行情缺口、快照资格及经济排序。收到送达状态未知或迟到成交时冻结受影响的新增，查询原命令身份并补核真实成交、费用和残量。停止发单后持续跟踪全部未结义务。到 T 结束普通经营，到 T_g 核对处置状态，若仍未结清则记录残余敞口、通知当班责任人并核验独立处置权限。

事故记录包括触发原因与时间、事实及快照水位、涉及订单及请求身份、保留义务、保护返回、恢复证据和责任人。恢复前复核私有流及盘口覆盖、资金和订单、当前模型与快照、授权及请求额度。按[分阶段放行](FINAL_SYSTEM_DESIGN.md#分阶段放行)留存通过记录。

切换前留存累计真实 Maker 成交额、净财富、参考权益、风险触及、当前快照身份与未结义务。Trader 按事件水位测量积压、P99/P99.9、完成决策数、选中/Unknown/拒绝比例与拒绝原因。历史探针在旧账中单独归因。正式经营按授权期对账成交额、成本和退出后的累计净利润。

允许报价的执行服务须配置 `model_lifecycle` 和 `core.mandate.operating`。仅执行紧急保护的服务可单独运行。

`operating-report` 使用实例配置核对检查点的环境、账户和部署绑定，并在报告中列出环境与部署标识。它读取包含关账切面的当前 Core 检查点，关账后的轮转检查点也保留该切面。开账早于 T，关账在 T 或之后发起。开账与关账切面取自账户核账完整、无挂单与在途命令、费用完整的对账；开账持仓不必为零；关账在处置截止前须已平仓，使处置期的退出成交、费用和 Funding 都计入本期，只有到处置截止仍未处置完的库存才带仓位关账。有持仓时按对账时刻时效合格的官方 Mark 计算持仓价值，没有合格 Mark 就不取该切面；亏损预算的权益锚是期初切面的交易财富（现金加持仓价值）。每个切面同时记录与交易所账户的逐项核对：现金项（账本精确现金对交易所钱包余额减持仓均价名义额，及对账允许的容差），以及同一次账户读取授予账户健康后的权益项（交易所保证金余额即钱包加未实现盈亏、交易所 Mark、持仓价值残差、总权益残差），残差原样输出。启用 Core 检查点时，新的关账切面在该次账户读取的账户健康应用之后触发下一次检查点写入，使检查点带有权益项；那次健康未补入权益项时，该项保持未知。从 WAL 恢复出尚未入检查点的关账切面也会触发写入。报告从检查点内的成交、费用、Funding 和现金记录重算精确交易现金差，再加上两切面持仓价值之差得到交易财富变化，收益率按交易财富变化计算，并输出两处 WAL 锚点、资本占用、决策和命令尝试计数。资本占用按 Core 应用时钟累积。新开账期间报告观察到的资本中性盯市回撤。纳入计算的切面须确认仓位且费用完整，持仓时还须有时效合格的官方 Mark。报告单列跳过的切面数，包含重启和时钟中断。缺少开账基准时两个字段均为空。连续市场路径的最大回撤仍需独立取证。有敞口的时间段缺少标记价、投影有缺口或现金差额不一致时拒绝输出。每单位账本成交额净收益以包含退出成交的全部账本成交额为分母。Maker 名义成交额按关账前取得的交易所标记统计，合并同一成交身份的迟到标记和订单归属，并单列识别单与非识别单。自成交双边归因仍待核验，合格 Maker 成交率为 NotVerified。

```sh
exchange-connectors --venue binance --environment "$ENVIRONMENT" --symbol "$SYMBOL" \
  operating-report --config "$INSTANCE_CONFIG" --checkpoint "$CORE_CHECKPOINT"
```

成交与现金按权威账本实际新增的身份计数，迟到费用按入账差额计入，重复通知不重复累计。当前账本每个交易所成交 ID 只能保存一条记录。有成交的报告会把自成交双边归因标记为证据不足，Maker 名义额仍需核验后才能用作经营表现证据。

WAL 回收前核对关账、Trader、学习状态及 Watchdog 接管所需的最早可恢复切面。

报告列出两处 WAL 链与核账身份、期间去重成交、交易所标记的 Maker 名义额、10⁻¹⁸ 结算单位的精确交易现金变化及其重算、已入账成交费用与 Funding、其他交易现金、外部资本流计数和净额、决策数与带命令的决策数。报告生成时核对请求合约和检查点的适配器绑定。费用和 Funding 使用实际入账金额。

## 新实例一次性部署清单（新实例、新 WAL）

R3 全部完成后只部署一次：旧实例关账留档，新实例在空目录、空 Core WAL 上启动。旧 WAL、检查点、学习状态和控制快照不迁入新实例，也没有兼容读取；旧实例目录原样保留作账务证据（§16.4「不得为清理删除实际未结责任、历史身份、WAL」）。资金/风险参数（50 USDC、5× 逐仓、7 天）沿用已审授权，本清单不改。每步写明条款与通过条件，任一步不通过即停止，不在主机上边跑边改。

下文 `OLD` 为旧实例名（当前 `binance-SOLUSDC-live-db2d8a9f`），`NEW` 为新实例名，`SHA` 为新发布摘要，`HOST` 为目标主机 SSH 名。

### 0. 放行前提（§15、§17 分阶段放行）

- [ ] main 上 M0–M4 与 #411 的接管 PR 已合并，IMPLEMENTATION_STATUS 顶部无未结的「实际消费者未接管」项；#408 的同版取证项已列好分母和时间窗。通过：交接页与 #485 当前评论一致。
- [ ] 维护者已收到部署前报告（源码提交、发布摘要、配置差异、经营开始时刻与 T/T_g、旧实例已消耗亏损额度不随新 WAL 保留的处理方式（见第 4 步）、旧实例经营报告状态、SOLUSDC 是否在 `fundingInfo` 列表中（见第 3 步）、已知 NotVerified 项）并明确同意。通过：同意记录在 #485 或 #mm-status。
- [ ] 目标机 CPU 额度已恢复：`/proc/stat` 两次读数间 steal 接近 0，云控制台 CPU 积分余额足以覆盖预热。通过：记录读数与时间；额度不足就不启动（2026-12-03 的退出原因即额度耗尽）。

### 1. 构建与并排安装（§16.3 持久化/状态身份；deploy/README.md「当前版本的不可变发布」）

- [ ] 在干净的提交上构建（macOS 用 Zig 交叉；需 `rustup target add x86_64-unknown-linux-gnu` 与 `llvm-tools` 已装在该精确工具链下）：

  ```sh
  bash deploy/bin/mm-deploy.sh deploy "$HOST" /absolute/build-output --toolchain 1.99.1 \
    --cross-zig --target x86_64-unknown-linux-gnu --glibc-version 2.39 --target-dir /absolute/linux-target
  ```

  不带 `--switch`：发布并排装到 `/opt/mm/releases/SHA`，旧服务不受影响。通过：输出 `installed releases/SHA`；`abi.json` 的 glibc 上限 ≤ 目标机 `getconf GNU_LIBC_VERSION`（2.39 是 2026-11 审计值，部署前再读一次）。
- [ ] 发布只含清单白名单文件（`exchange-connectors`、启动/停止脚本、`mm-mkconfig.py`、`mm-mkpolicy.py`、`mm-report.py`、`mm-preflight.sh`、清单与安装器、两个 systemd 单元、`abi.json`、`build-provenance.json`）。通过：安装器的清单核验通过。

### 2. 旧实例关账（§16.4 交接顺序 1–3）

- [ ] 停止新增风险：`mm-real@OLD` 为 inactive；`mm-watchdog@OLD` 已完成应急计划（`watchdog-report.json` 无未结命令）。
- [ ] 按身份向交易所只读核对零责任。凭据只经 systemd 的 EnvironmentFile 传入，操作者不读取 env 文件：

  ```sh
  for q in positions open-orders open-algo-orders; do
    sudo systemd-run --quiet --wait --pipe -p User=mm -p EnvironmentFile=/etc/mm/OLD.env \
      /opt/mm/releases/SHA/bin/exchange-connectors --venue binance --environment live --symbol SOLUSDC \
      query "$q" --state-dir /var/lib/mm/OLD
  done
  ```

  通过：持仓 0、普通与条件挂单均为空；否则先由旧 Watchdog 或有处置授权的流程清理，不进入下一步。
- [ ] 核验旧账本（必过）：`wal-verify --wal /var/lib/mm/OLD/core.wal` 与 `wal-verify --wal /var/lib/mm/OLD/emergency/core.wal`。通过：两份 WAL 无撕裂尾、全部检查点锚点核验成功；从输出记录最新 Core 检查点的序号与链哈希、最后 WAL 序号。
- [ ] 经营报告（视关账状态）：`operating-report` 只读取含开账与关账切面的检查点（关账切面只在开始时刻不早于 T 的平仓核账中形成）。
  - 旧实例已过 T 并完成平仓核账：运行 `operating-report --config /var/lib/mm/OLD/config.json --checkpoint <含关账切面的 core.wal.ckpt*>`，记录期末净财富、已入账费用与 Funding、外部资本流和未结义务。
  - 旧实例在 T 前停止（`binance-SOLUSDC-live-db2d8a9f` 于 2026-12-03 02:30 UTC 因 CPU 额度耗尽退出，属于此类）：没有关账切面，不运行该命令。按 §16.4 交接第 2 步「缺少可验证迁移时保留原证据，向交易所按身份核账」：保留旧目录全部证据；以上一项的交易所零责任核对为准；从 `wal-verify` 输出记录最新 Core 检查点序号与链哈希，从 `watchdog-report.json` 与 Runlog 摘要段记录末次核账的净财富、已入账费用与 Funding、未结义务计数（应为 0）；经营报告记为 NotVerified，原因写「期内停止，未形成关账切面」。
- [ ] `sudo systemctl disable --now mm-watchdog@OLD.service mm-real@OLD.service`，再 `sudo chmod -R a-w /var/lib/mm/OLD` 留档。通过：`systemctl list-units 'mm-*@*'` 无 active 单元（同一账户与 IP 只允许一个请求作用域，`--exclusive-request-scopes`）。

### 3. 切换发布与主机预检

- [ ] `sudo bash /opt/mm/releases/SHA/bin/mm-release-install.sh --release /opt/mm/releases/SHA --switch`。通过：`current -> releases/SHA`，daemon-reload 完成，单元与发布中的模板一致。
- [ ] `sudo /opt/mm/current/bin/mm-preflight.sh --required-free-gb N`。`N` 取旧实例实测：`du -s --block-size=1G /var/lib/mm/OLD` 中 WAL、检查点与学习状态的占用（§16.1 工程资源「实测」），不取经验值。通过：六项全部 PASS。
- [ ] Funding 上下限（只读公共接口，在目标机执行，不带凭据、不经 EnvironmentFile；不从开发机访问交易所）：

  ```sh
  d=$(mktemp -d)
  /opt/mm/current/bin/exchange-connectors --venue binance --environment live --symbol SOLUSDC \
    query funding-info --state-dir "$d" > "$d/funding-info.json"
  python3 -I -c 'import json,sys; e=json.load(open(sys.argv[1])); print(e["source"]["body_sha256"], [r for r in e["payload"] if r.get("symbol") == "SOLUSDC"])' "$d/funding-info.json"
  ```

  这是 `GET /fapi/v1/fundingInfo`（公共、无参数，只列出有调整的合约）。通过：记录响应摘要、接收时间，以及 SOLUSDC 行的 `adjustedFundingRateCap`、`adjustedFundingRateFloor`、`fundingIntervalHours`。SOLUSDC 不在列表中时不算失败：Funding 结算上下限不可得，参考期限截在下一次结算前（#646 的 Funding 支持依赖此项），在部署前报告中列为「维护者决定事项」。

### 4. 新实例身份、空目录与配置（§16.1、§16.2；deploy/README.md「Live 实例配置」）

- [ ] 实例名 `NEW=binance-SOLUSDC-live-${SHA:0:8}`，部署身份与实例名相同；不得与任何既有 `/var/lib/mm/*` 或旧配置的 `binding.deployment` 重名。
- [ ] 建空目录并复制凭据文件（不读内容）：

  ```sh
  sudo install -d -m 0750 -o mm -g mm /var/lib/mm/NEW
  sudo install -m 0600 -o mm -g mm /etc/mm/OLD.env /etc/mm/NEW.env
  ```

- [ ] 生成策略：沿用旧配置已审的账户、资本授权、亏损锚（`loss_reference_equity_product_atoms`）、保护权益与最大亏损、杠杆/保证金、退出和经营授权，以及账户起始时间 `inception_ms`；只换部署身份、经营开始时刻、T、T_g，三个时刻均为维护者给出的绝对纳秒（7 天经营期由维护者按开始时刻定 T）：

  ```sh
  sudo python3 -I /opt/mm/current/bin/mm-mkpolicy.py --from-config /var/lib/mm/OLD/config.json \
    --deployment NEW --operating-start-not-before-ns "$START_NS" \
    --expires-ns "$T_NS" --disposal-cutoff-ns "$TG_NS" \
    --account-product-access-confirmed --out /etc/mm/NEW.policy.json
  sudo chgrp mm /etc/mm/NEW.policy.json
  ```

  策略不含凭据；工具拒绝相同部署身份、缺少经营授权或不满足 now ≤ 开始 < T ≤ T_g 的输入，不推导任何时间、金额或比率。

  **已用亏损额度不随新 WAL 带过去。** 已消耗亏损 `safety.consumed_loss` 只存在于旧 WAL 与检查点中；新 Core 的亏损财富按「亏损锚 + 新账本交易财富（开账后再减开账现金）」计算，新账本从 0 起，所以新实例的已用额度从 0 开始，旧实例期间已消耗的亏损（含 2026-12-03 当晚 49.78→49.68 USDC 的部分）不计入。§16.1 要求「新授权生效前保留已消耗额度」，这一项须在部署前报告中列出，由维护者决定是否以及如何调整授权（例如亏损锚或最大亏损），本清单和工具不自行改动。

- [ ] 生成配置（签名只读查询，凭据同样经 EnvironmentFile）：

  ```sh
  sudo systemd-run --quiet --wait --pipe -p User=mm -p EnvironmentFile=/etc/mm/NEW.env \
    python3 -I /opt/mm/current/bin/mm-mkconfig.py --venue binance --symbol SOLUSDC \
    --out /var/lib/mm/NEW --live-policy /etc/mm/NEW.policy.json \
    --server-uncertainty-ms "$CLOCK_BOUND_MS" --exclusive-request-scopes
  ```

  `CLOCK_BOUND_MS` 取步骤 3 chrony 实测偏差上界。生成器核对账户实际为单向、逐仓、5×、关闭自动追加保证金，与策略不符即拒绝；完成前已调用 `validate-execution`。通过：输出 `config.json` 路径。
- [ ] 空 WAL：`/var/lib/mm/NEW` 下没有 `core.wal`、`core.wal.ckpt*`、`trader-learning-v3.json.gz`、`emergency/`。`mm-real-run` 在 `core.wal` 不存在时不带 `--resume` 启动，Core 从交易所账户事实（`execution.recovery.inception_ms` 起）建账；Trader 的学习状态按「学习统计的持久化」第 3 种结果从新 WAL 首条记录起完整记录，`history_lost` 应为空。

### 5. 启动授权（deploy/README.md「Execution 启动授权文件」）

- [ ] 维护者批准后写 `/etc/mm/NEW.authorization.json`（root 所有、0640、组 mm）：`schema=mm-real-adaptive-authorization-v1`，`approved_by` 为维护者，`approved_at`/`expires_at` 覆盖 T_g，`config_sha256 = sha256sum /var/lib/mm/NEW/config.json`，`binary_sha256 = sha256sum /opt/mm/releases/SHA/bin/exchange-connectors`，`account_product_access_confirmed: true`，`scope` 与配置的 venue/environment/symbol/account/exit_policy 一致。通过：两个启动器的授权核验不报错（步骤 6 第一行日志）。

### 6. 启动（谁负责：负责人会话在维护者同意后执行；Trader 是唯一写者和发送者）

- [ ] `sudo systemctl enable --now mm-watchdog@NEW.service`，再 `bash deploy/bin/mm-deploy.sh start "$HOST" NEW`。Watchdog 等待主进程租约；Trader 在观察到 Watchdog 就绪、保护就绪和时钟覆盖前不增加风险（driver 的新增风险门）。
- [ ] 启动后只读核对，不重启、不调试：`mm-deploy.sh status "$HOST" NEW` 的 cgroup CPU、内存、RSS；`exchange-connectors status --socket /var/lib/mm/NEW/status.sock` 的六个区域；`model_lifecycle.json` 的 `learning`（`history_lost` 空）与 `control-learner.json` 的 `execution_law_withheld`。通过：层级到达 FeedsHealthy；模型就绪由 Trader 进程内学习决定，不设固定预热时长。
- [ ] 经营证据按 #408 与 §17「持续高频经营验收」记录，绑定 SHA、`config_sha256`、模型身份和 WAL 水位。出现故障先停止新增风险并报告维护者，不在主机上反复重启（突发型 2 vCPU 额度会被耗尽）。

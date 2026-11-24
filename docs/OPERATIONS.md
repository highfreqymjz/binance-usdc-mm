# 运行手册：当前入口、发布与验收

## 目标双核心与现行运行器：严格区分

正式目标是 [双核心实施合同](DUAL_CORE_IMPLEMENTATION_PLAN.md) 的 **Trader + 独立常驻无交易权限 Learner** 和独立 fenced watchdog。当前已有独立常驻 `learner-evidence` CLI、持久 WAL 游标/检查点、历史评分与重过滤；Trader 仍保留协调线程和短命 `model-build` 构建进程。**仓库尚无目标 Linux 双进程 systemd/ACL/cgroup/OOM 的完整验收，也没有新的 Active→QVI 运行证据**。不可把已有 CLI 误记成成功部署；最新可信边界见[配置与证据真值账](CONFIG_AND_EVIDENCE_TRUTH.md)。


## 决策、订单与账户的核查顺序

先按 Release、决策序号和 WAL 水位抽取一个时段的全部决策。统计不挂、Keep、撤改、风险拒绝与超时的分母。仅对真实 dispatch 关联生效区间、ACK、Fill、取消或删失。等待预定 Markout 窗口成熟，再核对 Funding、费用、外部资金与退出后的持仓。按时间外样本比较版本并保存回滚身份。各阶段的现有工具与运行边界见下文。

## 0. 运行验收与禁止发送边界

同一冻结版本记录 Proposal 样本、ComputeDeadline、P99.9、Peak RSS 与 backlog。区分域内缺证、域外拒绝和有证经济等待。无发送 Shadow 不授予 Real 权限，也不能替代真实自身成交统计。见[验收合同](IMPLEMENTATION_ROADMAP.md)。

- 冻结源码 SHA、目标 Linux ELF/manifest、Release/Model/K/Value/T/g、Raw→Canonical source、真实账户规则/fee/request 间隔及硬无发送 Shadow 配置；在独立目录部署，绝不直接拿旧 State/WAL schema 当已迁移。
- Shadow 必须真正使用完整市场/联合后验/QVI/错误资格路径，保留 Shadow 无发送硬约束；Receive→Proposal 证据必须来自完整 Shadow。
- 每次运行记录真实 Binance 源覆盖/有效期、Hawkes/过滤数、QVI 决策数/秒、Proposal 数、真实 Send/Fill 数（在 Shadow 应为零）、ComputeDeadline、根部 g 处置求解次数、P99.9/RSS/backlog、Unknown 分类和保护状态。目标 300Hz 是轻量决策研究目标；不得用 300 次发送代替该指标。
- 当启用/改变服务器时间或请求额度相关代码，至少核实 source-clock uncertainty 与 driver/RequestBudget 使用一致的保守窗口，所有 Safety 预算/权限和实时重核仍有效；未知只使增加风险失败，不使保护性核账/撤单被禁止。
- 所有普通 Real 必须先具备数值/统计/同策略路径风险/完整 g/真实账户许可和独立用户授权；普通新风险诊断 gate 不得修改为硬编码放行。未执行/无目标机时明确 `NotVerified`；不启动 CI/模拟 PnL/未获准真实发送。

## 实例存储保护

`storage_budget` 由实例配置启用。示例使用 20 GiB 的实例分配空间上限和 10 GiB 的文件系统可用空间保护线。生成配置时以实际实例目录替换示例路径。启动时检查目录、已配置的 WAL 与诊断输出所在位置。运行时由后台采样磁盘，触限或采样失效后进入现有的受控停机流程。容量是采样得到的阈值，实际写入可能在两次采样之间越过阈值。实例目录以外的文件只会通过它们对已检查文件系统可用空间的影响被观察到。

普通 Runlog 默认保留 128 MiB。告警默认每份 32 MiB，保留当前文件和一个 `.previous`。事故快照及后续窗口合计默认 320 MiB，达到上限后保留已有事故并记录新的持久化失败。升级前已经超额的旧文件可占用超过新限额的空间，报告会显示其实际使用量。

`core_archive_retention` 和 `evidence_archive_retention` 分别控制对应 WAL 的归档删除机制。新示例省略删除阈值，等待恢复、学习与独立校验水位能够联合判定安全淘汰。`mm-report.py` 分开统计两条 WAL 的活动段和归档，以及检查点、学习、告警、事故和实例实际分配空间。

### LearningStore 离线压缩

停止写入该实例的进程后，用与实例相同版本的 `exchange-offline` 运行 `compact-learning --dir "$INSTANCE/learning"`（沿用该实例的全局 `--venue` 和 `--symbol` 参数）。工具先验证学习批次校验和、Core 水位链与待成熟索引，只压缩索引所在段之前的分段。压缩结果经校验后原子替换同名文件；原始批次字节、段顺序和水位不变。报告列出实际替换的分段数及其压缩前后字节数。写入者持有同一目录锁，不能与压缩工具同时使用。

压缩后，恢复和学习报告都需要能读取压缩段的新版本。压缩不淘汰记录、不改变 Core WAL 保留要求，也不释放历史订单或账务对象的内存；这些仍需单独完成依赖迁移。

## 1. 只读入口与 Shadow

~~~sh
cargo build --locked --release -p exchange-connectors
BIN=target/release/exchange-connectors

$BIN --venue binance --environment live --symbol BTCUSDC query instruments --state-dir /tmp/mm-public
$BIN --venue binance --environment live --symbol BTCUSDC shadow --config /absolute/config.json
~~~

BTCUSDC 仅示例；实际地区、账户和产品权限分别确认，451/403 不绕过。完整 Shadow 通过 canonical 请求账获取真实规则、时间、市场来源和运行状态。

Shadow 必须配置 runlog，拒绝 private/execution/control socket 和发送能力。没有 model_release_file 也没有 model_lifecycle 时只做真实公开采集，报告 ModelUnavailable，没有 Proposal；不会自动启用简化报价策略。配置 model_lifecycle 后由服务自己预热并安装模型，见 3a。加载带 SHA 的诊断发布仍须通过结构和来源校验；只有硬无发送 Shadow 允许诊断发布。Real 必须通过 `ModelRelease::admit`，不能用诊断发布绕过准入。公共样本和 Shadow 候选不是自身 Fill 或动作因果训练证据。

生成配置使用 deploy/bin/mm-mkconfig.py，并显式给出规则刷新周期/最大接受年龄、传输排空与服务器时间不确定度、请求范围独占合同。真实 rateLimits 重建每个窗口/维度/成本；模板数值不是实际保证。共享 IP/账户范围未隔离时不能声明独占。参数与完整调用见 [deploy/README.md](../deploy/README.md)。

## 2. 权威事实、未知与配置

- 规则、Tick/Step、交易能力、请求限额、服务器时钟和公开行情来自真实官方 WS/REST；保留 source/epoch/实际接收时刻/原始证据/有效期。规则有效期是运维接受策略，不是交易所永久承诺。
- 获授权账户从 commissionRate、Account/Symbol config、仓位/逐仓保证金/档位、全部适用订单、User Trades、Income/Funding 和私有流取得事实。运行中配置变化、缺口、未知或过期均使受影响新风险失效。
- **当前费率语义**：Maker Fee==0 的旧硬限制已去除；Core 状态及 QVI 入口检查版本化、未过期的有符号 Maker/Taker 费率，真实账户必须与 `commissionRate` 和实际币种/舍入核对。零/正/返佣本身都**不等于**盈利或 Real 新风险资格。Funding、实际退出和账户周期核账尚 NotVerified；缺真实账户来源或执行资格仍拒绝新增风险。其他 ISOLATED、账户和交易所硬约束不因费率修复而放宽。
- 凭据只通过受控环境文件/凭据引用，不写代码、Git、日志或 Incident。没有提现/转账权限。examples/binance-shadow.json 仅说明配置结构，不能改开关成为资金委托。

## 3. 因果观察、学习与固定 M

Session 已移除 Held/Frozen 等经济等待队列。public/private/side/no-message/reconciliation 观察立即以 Event::EvidenceApplied 进入 Core，同事务保存真实 canonical 事实与 JointPosterior。隐藏物理成交先改变分支财富/库存，通知随后条件化；真实 Ledger 按实际 Fill 身份记一次。未知交付期限和空历史页面不能标 no-fill。

固定 M 中，真实观察只移动同一 b(Z,Θ)、账户和 r，由 rooted window 在线求解根决策；不逐笔重新求解整个 T。官方 Mark 的连续财富采用分支物理库存和实际合同单位。当前有限 continuation/有限 cubature 不覆盖任意连续实时状态；域外与计算超限分别报告 OutOfDomain/ComputeDeadline。

长期自身学习从持久 Core 事件派生冻结决策预测、真实命令/订单生命周期、成交/费用和成熟 Mark。独立 LearningStore 保留索引/游标/段完整性，与恢复 WAL 和60秒 Debug 分开；存储失败锁存并阻断相关新风险，不能丢标签后重新起 prior。具体容量来自当前运行配置与实现，不能依赖本文件旧常量。没有真实自身订单则没有这些执行样本。

`learning-report --config config.json --dir learning/` 使用配置中的 `core_wal`，要求从 Initialize 开始完整保留、当前格式的真实 Core 历史。报告先调用原 Core 状态转移重算，再逐项核对长期记录、预测分数和后验及归档截止的 WAL 链。正常轮转段会读取，缺段、旧格式、内容变更或错账户/单位均拒绝；检查点不能替代缺失的中间证据。归档截止之后追加的 WAL 不影响该截止核验。没有已评分预测时，`joint_prediction_recomputation_verified=false`；核验记录不授予统计或经济资格。

## 3a. 自动模型生命周期

配置写 `model_lifecycle` 后，服务从真实提交证据进入 Warming 并尝试拟合；可按 `--lifecycle` 生成，但**`examples/binance-shadow.json` 是 PLACEHOLDER：1000 USDC/10 USDC/100 BTC 不是可投入账户的范围；`examples/model-lifecycle.json` 的 `joint.reduce=null` 不具备带仓处置动作。** 当前生成器在正式 lifecycle 入口提前拒绝这两类输入，不允许原样作为完整自动 QVI 配置。操作者须在相同产品真实计量单位下明确资本、最大亏损、最大库存，并提供可识别的 Reduce 结果律及真实支持域；否则只能进行不假冒经济资格的公开市场统计。生成器从 `core.mandate` 派生 `sizing`、库存和亏损域，不擅自缩小；纯公开 Shadow 的有限估值 T 写入 Core 与 lifecycle 两处，但其余所有风险/委托授权字段保持 null，且 private/execution/control socket 和发送能力仍全部关闭。服务解析/种子/容量、固定 g/Funding 与目标机模型构建还需按当前 SHA 实测，不能因为生成 JSON 成功而宣称 ModelReady。[详细验收](CONFIG_AND_EVIDENCE_TRUTH.md)。

|字段|含义|
|---|---|
|`mandate`|评估 mandate，内容与 `release-plan --mandate` 相同，但不含 `contract`、`joint.seed` 和 `joint.seed_catalog`（由绑定的合同和已提交的 Core 状态提供）。`expires_ns` 是实例的绝对 `T`。`next_funding_ns` 为 null 时取已观察到的资金费结算时刻。`depth_ahead_levels` 给出档数时，按种子时刻的订单簿实测前方市场量。|
|`execution_latency_seconds`|生成 Hawkes 计划所声明的执行延迟。|
|`minimum_records`|首次拟合前窗口须有的记录数，以及两次尝试之间须新增的记录数。它限制拟合线程的运行频率，不代表这么多记录就足够。|
|`window_wire_bytes`|一代证据窗口保留的原始字节数。一代写满即封闭；每次拟合也会封闭当前一代，采集在线程内只交出已封闭各代的共享引用，拟合线程自行读取。封闭各代按新到旧保留：写满轮换时保留一代容量，拟合切割时保留两代容量，保留的原始字节上限为三代容量。|
|`learner_directory`（可选）|独立 Learner 的绝对状态目录，与 Trader 的模型目录分开。同一配置的 `learner-evidence` 入口从已提交 WAL 预热、拟合和评分。Trader 从其响应中核对并暂存候选。恢复使用该目录中的窗口及评分检查点。省略此项时沿用服务内采集。|
|`builder_memory_bytes`|可选。模型构建进程的地址空间上限（字节）。校准和求解在服务自己启动的独立进程里运行（同一可执行文件的内部命令 `model-build`，无网络、无凭据、不发单，只写暂存的发布文件）；超过上限只结束这一次构建，服务报告拒绝原因并继续用已安装的模型。不给时没有单独上限，该进程只是内核 OOM 时最先被结束的对象。|
|`builder_cgroup`|可选。操作者预先建好并委托给服务用户的 cgroup v2 目录（自行设置 `memory.max`、`cpu.max` 等）。给出后，构建进程在读作业之前把自己移入该 cgroup，移不进去就拒绝构建；此时的上限是常驻内存上限，由内核执行。|
|`upgrade`（可选）|失配监控与自动替换：参考水平所用记录数、每条记录的容许差额、重建界与停止界、候选评分所需记录数与最小得分增益、单写者自行追平的记录上限、评分期间保留的记录上限。不配置时，活动模型只会被退役。|
|`own_orders`（可选）|资格计划与成熟时间。配置后每次构建都纳入本实例真实的自身订单证据。|

启动与激活：

- 启动时先恢复 WAL 中已安装代际对应的发布文件（`model/release-<代际>-<artifact 哈希>.json`）。重启本身是观察中断，该代际随后被退役，并从证据重建下一代。
- 没有模型时进入 Warming。校准、构建或校验失败会留下具体原因，窗口继续增长，不会用简化模型顶替。
- 发布文件先落盘并 fsync，再由 Core 记录安装；先验在之后的定时点形成。
- 模型激活在进程内完成，不需要也不应打开控制 socket。

进程分工：配置 `learner_directory` 后，独立常驻 `learner-evidence` 按 WAL cut 消费、预热、执行评分与候选构建请求；服务中的 collector/fit/score 线程仍负责协调与响应。校准/构建仍由单独无交易凭据的短命 `model-build` 执行。若省略 Learner 目录，保留旧服务内 Collector 路径。两进程 cgroup/ACL 与真实 OOM 仅代码路径，不是现有 Linux 验收结果。

处理器分工：Trader 内仍存在以低优先级运行的协调线程；独立 Learner 及其短命构建进程的 CPU/RSS 隔离必须在目标 Linux 通过 cgroup/权限和故障实验验证。nice/affinity 不是物理内存隔离，也不能凭编译确认故障独立。

采集落后：服务不等采集线程。交接队列满时该批次不入队，下一批入队时采集线程从已提交的 Core WAL 把缺的批次按原顺序读回并重建（同一组函数、同样的前后状态；Core WAL 不含原始字节，这些批次只带规范身份）。读不回来的（尚未落盘超过等待上限、已归档）才在窗口里记为 `worker_lag_unrecovered` 断点；它是本进程的处理滞后，不是行情来源缺口。`dropped_batches` 是未能交接的批次数，`recovered_batches` 是读回的批次数。

在线统计：模型安装后，采集线程按该模型的物理 Hawkes 律对到达的记录逐条计分，`model_lifecycle.json` 的 `online_statistics` 给出每个通道的事件数、对数强度和、补偿量以及覆盖的交易所时钟秒数；事件数与补偿量之比接近 1 表示该通道的强度仍被这条律描述。它是预测诊断，不参与决策，也不替代在位模型的预测得分与失配累计。

只读观察：`model_lifecycle.json`（状态、代际、artifact 哈希、证据水位、窗口大小、拟合次数、拒绝原因、参考得分与失配累计、最近一次替换结论、候选等待安装与安装到先验形成的毫秒数 `candidate_wait_ms`/`prior_wait_ms`）和 runlog 的 `model_lifecycle` 事件。`send_authorized` 恒为 false；发送权限不由生命周期给出。

异常与恢复：

- 源缺口、模型故障或重启后，代际被退役并重新预热，同一运行目录不再永久停在 ModelUnavailable。有未决订单或命令时内核拒绝退役，先由保护路径撤回。
- mandate 的 `T` 已过时不会再开始新代际，需要新的实例合同。
- 候选评分期间若 WAL 段已被归档，只读回放失败，候选被放弃，在位模型保留。
- release 构建为 `panic=abort`：后台线程中的 panic 会终止进程，按普通崩溃恢复处理。

重放确定性的验收：对运行过模型的实例执行 `exchange-offline … wal-verify --wal <core.wal> --full-replay`。它从第 1 条记录重放整份 Core WAL，并要求每个检查点序号处重放出的状态摘要与在线进程当时写下的检查点相同；状态包含联合后验、假设权重、代际和最近提案，所以 `consistent=true` 即同一前缀重放得到同一后验和同一 QVI 输入。需要所有 WAL 段在位。

Real requires `ModelRelease::admit` for every initial or replacement installation. Static mode requires a SHA-bound `model_release_file`. Adaptive mode instead requires the separately approved `mm-real-adaptive-authorization-v1` schema, both `upgrade` and `own_orders`, and releases stored under the instance directory. Core and lifecycle use the same finite absolute `T`, no later than authorization expiry. A missing production qualification leaves model admission closed; a public or Shadow sample is not own-order evidence.

实时 Shadow 和已授权 Real 均从正常运行时已提交的证据学习，继续使用该实例现有的公共/私有证据 WAL、Core WAL 和 runlog。不另外录制行情或创建诊断 WAL。实时验收直接查看该实例的 `model_lifecycle.json` 和 runlog；Shadow 保持零发送，Real 的授权与准入不变。

## 3a-1. 公共市场学习器（没有经济生命周期时）

配置写 `public_learning`（与 `model_lifecycle` 互斥；`mm-mkconfig.py --public-learning examples/public-learning.json --public-learning-origin-ns N` 生成）后，同一配置的 `learner-evidence` 入口成为只读的公共市场学习器：按 Trader 发布的已提交 WAL 切点顺序消费 Core WAL，维护滚动窗口，用现有物理 Hawkes 拟合估计买卖主动成交强度，再把新候选与在位候选在同一段后续记录上按在线对数似然比较，胜者才替换。它不需要资本、亏损、库存或 Reduce 律，也不产生这些量的任何结论。

- 进程：`mm-learner@INSTANCE.service`，用户 `mm-learner`（Trader 组内，只读其运行目录），无网络，`MemoryMax=512M`、`CPUQuota=80%`、`Nice=19`；只持有自己目录的锁，不写 Core WAL、不改 Core 状态、不发单。杀掉或 OOM 不影响 Trader。配置了 `public_learning` 的 Trader 把 WAL 写成组可读并每秒发布一次已提交切点。
- 窗口：有界滚动流。每条被接受的记录只留拟合读取的内容（接收时刻、交易所事件时刻、买卖主动成交手数、盘口失衡、序列边界），`window_receipts` 是保留条数上限，最旧的随新记录进入而离开；完整审计证据只在 Core WAL。在线强度记忆和评分累计不随旧记录离开而重置。
- 状态目录 `public_learning.directory`（不得等于实例目录）：`public-learner.json`（只读状态：WAL 水位与链哈希、窗口、拟合/拒绝/替换计数、候选与挑战者的在线统计）、`market-candidate-<record>-<sha16>.json`（候选及其来源：WAL 区间、链哈希、样本数、留出集得分与泊松基线）、`public-state-v3.json.gz`（位置、门控状态、滚动窗口与评分）、`retention-v2.json`（学习器已确认的 WAL 书签）。
- 恢复：重启读回检查点，候选、挑战者、在线评分、门控状态和窗口原样保留，从位置书签接着读，不重复不遗漏，不需要重读历史。拟合结论、挑战者结论和开始拟合都会立即落盘。
- WAL 留存：Trader 只归档学习器已确认位置之前、且被保留检查点覆盖的 Core 段；学习器从未确认时不归档任何段。归档目录的删除由 `core_archive_retention` 决定：设了上限后，本地不再支持从创世记录全量回放，恢复依据是保留的检查点及其后的 WAL，验收须写明是「检查点恢复一致」还是「创世全量回放一致」。
- 资格：`economic_qualification` 恒为 `none`。公共预测合格不是自身成交、排队、退出或财富的资格，也不解除 Gate 0 对真实研究资金、最大亏损、最大库存与 Reduce 律的要求。

## 3b. 双进程目标的操作与验收合同（公共市场学习器已在目标机验收；联合 QVI 尚未）

两阶段现状：**公共市场学习**（3a-1，`learner-evidence` + `public_learning`）已在东京主机按七项验收通过，见 `docs/evidence/2026-11-23-tokyo-public-shadow.md`；**联合模型生命周期与 QVI Shadow**（3a，`model_lifecycle`）的独立 Learner 入口代码存在，但在 #262 的真实经济输入给出之前没有目标机验收。下面的合同对两者都适用。

Trading Core 只能在它本身的账户/资金/风险授权下发送，独占真实 Core WAL、订单 FSM 与后验。Learner 只读已提交 WAL（含 source/epoch/时间及 chain hash）、成熟标签和版本化统计状态，不持有凭据或账户写权限；独立进程通过 cgroup v2 memory.max/cpu.max 限制，不以 nice/affinity 代替内存隔离。Learner 崩溃、OOM、重启、停止或积压时，Trader 必须继续真实核账、已授权撤单与减险；旧模型失效则停止新增风险。

Learner 使用持久已提交 cut 继续统计，WorkerLag 可从仍在位的 WAL 补读，SourceGap 必须结束观测区间，不能伪造沉默。模型候选写内容寻址工件，包含版本、支持域、同 T/g 的价值和风险身份、训练/重过滤 cut；Trader 核对当前实际账户、模型状态、未决订单及完整因果追平后才能 WAL 原子激活。旧提案失效，不重置亏损/仓位/预算；不兼容则拒绝并继续保护。

首次双核验收必须记录冻结 Release SHA、真实行情/账户覆盖、真实 ObservedPrior/ContinuousAssessment/QVI 或明确拒绝、per-decision 计算量、Peak RSS、接收至提案 P99.9、安装/重启延迟、Learner OOM/失联时 Trader 的保护、带后验 checkpoint 的 WAL 全链重放。当前主机证据尚无这一完成记录。Shadow Send=0；真实自身订单采样须另行授权，不可用虚拟 Fill 代替。

## 4. 离线构建与资格

模型构建模块现在随服务一起编译，在线生命周期与下列离线命令调用的是同一套代码。离线命令保留为独立核验入口，不再是运行前必须人工执行的步骤。

离线工具以 --no-default-features --features offline-tools 构建 exchange-offline，不含发送入口：

~~~sh
cargo build --locked --release -p exchange-connectors --no-default-features --features offline-tools --bin exchange-offline
~~~

~~~text
exchange-offline release-plan --service config.json --mandate mandate.json --spec spec.json --plan plan.json \
    --execution-latency-seconds MEASURED_ONE_WAY_S --core-wal core.wal
exchange-offline export-training --service config.json --spec spec.json --evidence-wal evidence.wal --output dataset.json --scratch tmp/
exchange-offline calibrate-release --plan plan.json --dataset dataset.json --output build.json --report report.json
exchange-offline build-release --input build.json --output release.json
exchange-offline verify-release --input release.json --dataset dataset.json --plan plan.json
~~~

上述普通 build/verify 均保留严格的 **Real 生产准入**。在完整联合模型尚保留连续域/统计/路径风险 Unknown 时，只有真正硬无发送的 Shadow 可以显式选择诊断版本：

~~~sh
exchange-offline build-release --diagnostic-only --input build.json --output diagnostic-release.json
exchange-offline verify-release --diagnostic-only --input diagnostic-release.json --dataset dataset.json --plan plan.json \
    --joint-support-report joint-support.jsonl
~~~

`--joint-support-report` 可选，目标文件必须不存在。验收时检查命令退出成功，且 JSONL 末行 `complete` 的指纹与首行 `support.release_fingerprint` 一致。逐字段的范围仅针对报告声明的坐标域；完整导出不表示离开该域的路径已有误差界，也不授予 Real 资格。

`--diagnostic-only` 只跳过发布时的生产经济资格断言，**不会**跳过 Joint 结构、来源、支持域、数值构建条件、模型身份或完整重建；输出的 `production_admitted=false` 不能用作资金许可。Shadow 由 `run_shadow` 硬拒绝私有数据、执行及控制 socket 后才允许加载结构有效的诊断 Release；Real 的 Session 仍强制 `ModelRelease::admit()`。诊断过程中碰到 `OutsideSupport`、错误上界 Unknown 或传播失败，应记录真实反例而不是退回 Dense、使用固定报价或者在 Real 放松门禁。

`--core-wal` 从真实 Core WAL 的最终状态生成 `joint.seed`/`seed_catalog`（与在线条件化和训练导出相同的观测特征；有活动订单或未决命令时拒绝，须重过滤）；`--execution-latency-seconds` 是实测部署延迟，写入计划的 Hawkes 方案。`joint.physical_hawkes` 为 null 时，`calibrate-release` 以交易所事件时钟（成交 T、深度 E）拟合物理时间 Hawkes 并绑定通知律的校准身份；单相位公开交付率由实测“接收−交易所时间”得出，私有交付保持 Θ 先验。生成器的 `minimum_review_seconds`（不小于实测的接收到决策回路时间）给出在线可选复核计划 δ = maximum_review_seconds/2^k 的下限，由 Bellman 最大化在其中选。订单数量由账户决定：mandate 给 `sizing: {protected_product_atoms}` 并留空 `order_lots`，`release-plan --core-wal` 与生命周期构建在记录的官方 mark 下推出数量域：q_min 为交易所最小合法量，q_max 为 min(交易所最大量, mandate 授权的最大持仓)；不在构建时按当时的保证金截断。每次决策由 Core 按实时账户过滤动作：任何执行前缀可达的持仓超出现有持仓的部分，其全部要求保证金（固定杠杆派生的初始保证金率、维持保证金与退出储备取大）须由可用保证金承担，现有持仓的理论保证金不视为可复用；可达持仓的全部要求须在权益之内。余额变化无需重建即改变可行数量。`resolve_sizing` 保留 `[q_min,q_max]` 内的每个整数手数。公开 Shadow 没有账户，数量域只取交易所最小合法订单，作假设估值，没有经济资格。域为空时模型没有 Post 动作，继续观察和学习，不拒绝构建；持仓上限至少覆盖种子自身的库存，以便处置。决策时 Core 仍按实时保证金和敞口过滤动作。发布目录另保留实际种子状态及已识别的 Reduce 数量。在线按实际价格过滤并交错评价目录内价量，目录外的整数手数缺发布转移律。

统计资格的前瞻检验用 `exchange-offline compare-prequential --model 发布谱系学习日志 --baseline 基线谱系学习日志 --split-ns 留出起点 --alpha α`：两份日志须对同一批真实观测打分（基线谱系用 `replace_model_refiltered` 在同一段证据上重过滤）。按 Core 序列对齐 `prediction_scored` 记录，报告留出期累计对数似然比的运行最大值是否达到名义阈值 ln(1/α)。日志本身尚未验证 Ville 检验所需假设，因此不会据此拒绝基线。公开行情分数不给任何自身订单分量授予资格。T 后处置 g 必须由 `joint.generated_exit`（`dispose_seconds`、容量、`tail`）从生成的执行目录产生：有在途命令时等回报，有报价单时并发全部撤单，之后用已识别的 reduceOnly IOC 平仓。输入必须符合当前严格 Rust schema；该 mandate 是评估/生成合同，不自动成为 Real 资金授权。Generator.joint 要有真实 causal posterior seed、独立的 physical_hawkes、通知 law、传播/容量合同、显式 exit/reduce。公开 receive-time Hawkes 拟合不能替代物理时间模型识别。公开队列/延迟先验不可冒充真实自身订单证据。

训练导出使用 dataset v3：保留逐包 source/epoch/receive/apply/交易所时间语义、覆盖游标、本次真实观测字段，以及有容量限制的原始 JSON 内容表。CanonicalOnly 明确原始字面编码不可得；不能补写默认精度。每段初始 canonical 快照与真实来源时间独立于模型 `prior_time` 和首包新观测。需要模型先验的评分要求初值时刻与序列开始一致，不能把旧 seed 随分段平移。市场拟合只消费实际收到的字段；Mark/BBO 差值是各自最近收到值构成的异步信息坐标，其拟合不证明同步物理价格或连续观测密度已识别。

可配置 order_lots、独立订单价格与层级支持等并不证明全合法动作覆盖；节点/容量不足不得缩成一手或删正概率 outcome。joint.reduce 仅在所声明 scope 下生成受限 IOC 减险 law；参数 provenance 不构成未来经济资格。旧 exit_ticks/failed_exit_probability/failed_exit_ticks 的诊断字段不构成 Joint 的终端 g。

发布准入核对模型输入、统计来源与固定处置合同；不要求在发布时预先证明将来每次决策的数值误差。在线候选仍须有实际后验误差界、同 `T/g` 续值、真实配对资格和独立路径风险资格。`paired_wealth_coverage` 报告两侧的实际核账现金、未尝试、未结清和保护接管，不签发 `ActionEvidenceSummary`。真实留出评分、模型 SHA 或 build/verify 成功均不授予新风险；禁止把缺失项填零。

## 5. 绝对 T/g 与资金委托

当前状态版本为 90，连续提案重放版本为 65。含旧版本连续提案的 WAL 需由对应版本重放。跨版本迁移仍待验证。升级前保留原始 WAL 和匹配的二进制，并按对应版本完成未决命令和账户核账。

RiskMandate.expires_ns 是绝对经营终点 T；数值 window/review 不会重新授予时间。普通 Maker 风险只允许在授权内；T 后按固定 g 撤单、核账和处置，资金/费用确认可晚于 T。

JointExitContract 在同 K 下选择固定可观察 g。dispose_until=Tg 是有限处置图边界；tail:null 要求边界 resolved，否则拒绝。tail 存在时只有经过精确闭包/吸收/区间残差重算的有限平稳子域可接无限续值，不把正 survival 删除。当前子域不支持一般多分支/pending/连续状态退出；数学边界见验收 §9。

资金委托必须明确账户、市场、准许动作、quote_sides、max_absolute_quantity_atoms、max_gross_quantity_atoms、max_holding_ns、max_exposure_atom_ns、最大可接受损失、资本与原 T/g。exit_policy 必须等于 Artifact::approved_exit_policy_identity 的实际政策身份，绑定 g 的经济语义；求解容量和容差不改变该身份。设置一个非空任意字符串不再足够。

路径敞口/持仓时钟和本机已观察的损失、margin crossing 锁存进入 State/WAL，不因重启或发布重置。它们是实际保护，不证明模型已覆盖未通知物理路径、强平/ADL 和连续首次穿越。

## 6. 重启、重过滤与模型替换

- 重启保留 retained posterior、θ/Hawkes 记忆、交付/去重水位、模型/价值/风险身份、真实账务及已用资源；发送权限、私有健康、旧 Proposal 和 dead-man 租约不自动恢复。
- ReactivateContinuous 已有显式校验入口，不再是“永远没有恢复入口”。恢复需要完整因果证据和当前 known projection/订单/资源/时间/模型相容，不能将停机当无消息或将晚到证据回填过去。
- ReplaceObservedModel 从保留因果历史以新模型亲自重滤，再验证当前状态及原 T/g 后原子替换。待发普通风险命令必须先按原决策完成或撤回；现有订单/UNKNOWN、已用资源及观察身份必须迁移相容。无法相容则拒绝，保护职责继续。
- 配置了 `model_lifecycle.upgrade` 时，替换候选的重过滤由后台按精确的 WAL 切点只读完成，单写者只追平切点之后的记录，再用同一个 ReplaceObservedModel 事件原子安装；基点仍是该代际自己记录的先验。
- 后验无法重建时由 RetireContinuous 结束代际，公共来源取新的历史原点，下一代需要自己的安装和先验；这不是清 prior 取得资格，退役的后验不会被重新启用。
- 不能改 checkpoint/release 的版本号、删 WAL、清 prior 或等待固定 warmup 来获得资格。旧 schema 原始证据保留；完整历史重过滤或严格有界迁移有依据后才处理升级。

源码审查基线 4c17feb 中，`engine.rs::STATE_VERSION=27`、Joint law schema 检查为 4、builder 标识为 v13；其余 Release/Action Evidence schema 必须在部署前从同一版本的源码及不可变 Release 核对，不能仅依靠历史 Markdown 数字，同版本 State 由当前源码真实编码/解码并核对摘要；最终操作前须确认二进制、源码合同和制品版本一致。旧 rolling clock、held queue、缺 required nullable 字段的合同明确拒绝。Program/Artifact、训练数据和拟合配置必须声明同一固定 `time_origin_ns`；所有 T/g 数值坐标相对该原点，授权截止仍用绝对整数纳秒。禁止以每次重启重设原点或减去已经浮点化的 epoch 秒。Frame.wall_time_ns=0 仍代表没有墙钟证据，不用于交易所→本机延迟统计。

模型故障、源缺口、未知历史、OutOfDomain、ComputeDeadline、AuthorizationDenied、EconomicWait 和 ProtectiveActionRequired 分别记录；不能把零新单统称无机会。更换文件、配置或重连不会自动清除 ModelFault。

## 7. 不可变 Linux 发布

只有完成最终源码提交并在匹配目标架构/ABI 的 Linux 构建机上使用精确已安装工具链，才产生生产 release：

~~~sh
deploy/bin/mm-release-build.sh --out /absolute/build-output --toolchain VERSION --model-release /absolute/model-release.json
deploy/bin/mm-release-install.sh --release /absolute/upload/RELEASE_SHA
deploy/bin/mm-release-install.sh --release /absolute/upload/RELEASE_SHA --switch
~~~

VERSION 必须是精确 Rust 三段版本，RELEASE_SHA 是 manifest SHA256 目录名。脚本拒绝脏源码/未跟踪构建输入，绑定 source/Cargo.lock/compiler/target/bin/model 身份。安装核对完整文件集合、哈希、模式、无链接/特殊文件、ELF 架构和可选模型身份，锁内拷贝后再次核验/fsync/原子发布。既有版本也重新核验，不覆盖。

切换必须停服务并完成必要撤单核账；脚本不自动启停服务。ELF 架构相同不代表 ABI 或实际系统调用已验收。mm-install.sh 的开发 manifest 明确 non-production，不能启动生产 Real/watchdog。

## 8. Real 与独立保护

**本次没有 Real 授权；完整生产准入尚未闭合。** 源码入口已具备以下检查，真实效果仍须获授权账户和目标机实测：

1. Real 与 watchdog 使用同一不可变 Linux release 的 launcher/binary，完整验证 manifest。Real 要 private=true、execution、owner-only control socket、runlog、SHA-bound model_release_file (static), or explicitly authorized model_lifecycle (adaptive)，禁止 inline release。
2. /etc/mm/INSTANCE.authorization.json static uses mm-real-authorization-v1; adaptive uses mm-real-adaptive-authorization-v1, 包含 approved_by/approved_at/expires_at/config_sha256/binary_sha256/scope；scope 与实际账户、venue/environment/symbol/exit_policy 一致。文件必须 owner-controlled、非链接、无组/其他写权限，读取有界并验证读取期间未变化。不能自动生成签字身份或扩大已授权范围。
3. Real 启动授权未过期；Watchdog 可在原新风险授权已到期时继续既有保护，但不能重启普通风险。readiness 核对两进程实际 executable SHA，失配不接收旧 heartbeat。
4. 独占发送 Term、WAL 完整恢复、未知/外部订单核账、实际限额/资金预留与 durable-before-send 在任何新增风险前完成。请求结果不明保持 UNKNOWN/预留，禁止凭超时盲重发。
5. 已生效 countdownCancelAll、健康续期与独立 fenced watchdog 是新增风险前提。watchdog 不续期主进程 dead-man，不扩大敞口。低频 worker 检查接管 WAL 上限和 emergency 存储，租约检查不执行完整 WAL 扫描；本机可接管不等于未来网络撤单成功。
6. 故障/stop 走 FreezeNewRisk → FenceSender → 普通及适用 Algo/条件单 CancelAll → Query/Reconcile → 已授权 ReduceOnly Exit → 核验 Clean/Unclean。Cancel 响应、ACK、停止进程均不证明零残单/零仓位。

代码对适用普通/Algo 撤单分别记 service write 并查询活动订单；有资金的 Clean 需要本次停止的撤销确认及之后的核账。交易所不可达保持 ExchangeUnreachable/ResidualOrders/ResidualPosition/Unclean。禁止用真实资金主动尝试未经许可的危险故障。

## 9. 只读运维、日志与验收

~~~sh
/opt/mm/current/bin/mm status --socket /var/lib/mm/INSTANCE/status.sock
/opt/mm/current/bin/mm monitor --socket /var/lib/mm/INSTANCE/status.sock
/opt/mm/current/bin/mm incidents --runlog-dir /var/lib/mm/INSTANCE/runlog
~~~

status.sock 只有读权限；control.sock 不对 Shadow 开放。status 也可按 CLI 使用 --state-dir 读取本地快照；查看器不取得交易所发送权限。

| 证据 | 留存与边界 |
|---|---|
| 时间链 | receive/decode/book/observe/belief/qvi/proposal/admit/durable/send/ack/private/reconciled；本机耗时用单调时钟，外部时间保留不确定区间 |
| 正常 Debug | 默认60秒，可配置30–60秒，受条数/字节/磁盘界限制；不删除恢复或学习证据 |
| Core/Raw WAL | durable intent、事实/资金、UNKNOWN/保护/恢复身份独立保留，不能当短期 Debug 轮转 |
| LearningStore | 冻结预测、真实生命周期/Fill/费用/成熟 Mark、游标/段完整性和未成熟标签独立持久化 |
| Incident | 冻结事前/事后窗口、第一处分歧、模型/代码/规则/账户身份和 Unknown，不能虚构唯一因果根因 |
| 性能目标 | Receive→Proposal P99.9≤5ms，Receive→Admitted Send P99.9≤10ms；当前未取得最新目标机达标证据 |

最终人工验收记录实际 code/model/config/risk/schema SHA、主机/内核/CPU、时间、真实命令与结果、完整阶段 P50/P95/P99/P99.9、peak RSS、WAL/恢复/UNKNOWN 和保护证据。执行与本次发布有关的确定性 Core、账务和协议不变量检查；不新增 CI、模拟交易所、策略 Backtest 或数值 Oracle。最新测试回报见 IMPLEMENTATION_STATUS；有限输入通过不能代替统计或真实经济结果。

历史部署记录包含目标机缺少工具链、公共 Shadow 入站过载及缺少 ModelRelease。每次部署需重新核实目标机环境、同版模型的支持域及真实账户授权。

### 唯一的在线联合控制路径

在线只有一条受支持的入口：以实时联合后验为根的 Rooted Sparse Window（`joint.rooted_window`，发布时必须存在）。Alpha continuation、Dense 网格值及其门控已从代码中删除，不再作为发布或运行模式存在。带 `continuation` 或 `value` 字段的旧 release JSON、带 `ContinuousEvidence` 记录的旧 Core WAL 不再能解析，需按当前 schema 重新生成 release、重新建立会话；有未结清的真实订单或 UNKNOWN 命令时不得这样做，必须先完成核账。

## 同一发布的验收记录

保存决策分母，并按经济等待、自身样本不足、模型域外、计算超时、授权拒绝及优先保护分别计数。关联当次可知水位、选中动作和基准、实际发送与核账结果。对于历史运行，使用该次代码、二进制、模型、费用和配置身份解释结果。

上线校准版本时，重新检查当前订单、账本及已消费的风险额度。确认新联合核与 `T/g` 续值匹配，按因果前缀重过滤或验证后验迁移误差，记录激活及回滚身份。协议异常用无发送的真实消息重放复核，覆盖取消在途成交、重复与缺失通知、未知发送结果、快照断层、费用变化和有仓重启。经济报告单列真实订单覆盖、库存周期净财富、资本占用时间、强退成本和回撤。

### Full QVI Shadow configuration preflight

Run the same service configuration and public-only transport checks used by Shadow before opening streams. Match the CLI identity to the frozen deployment file.

```sh
exchange-connectors --venue binance --environment live --symbol BTCUSDC shadow --config "$SHADOW_CONFIG" --validate-only
```

A successful preflight prints the normalized configuration hash and release or lifecycle selection. Target acceptance additionally requires the approved research limits, same-contract rules and fee evidence, a release covering reachable inventory, continuous evaluated decisions, and independent WAL and fault-isolation evidence. Candidate diagnostics identify the accepted Core WAL input by sequence and frame hash. Group commit may still be pending at evaluation time. Retain the complete WAL when using these fields for verification. Missing or oversized diagnostics leave the corresponding assessment incomplete for acceptance.


### 真实执行识别（Identification）

用于解决冷启动循环：自身执行律在取得真实证据之前一直是 NotIdentified，阻止一切正常新增风险。识别阶段的授权写在 mandate 的 `identification: {"expires_ns": …}` 中，截止时间不能晚于 mandate 的 T。实验损失上限就是 mandate 已有的 `experiment_loss_product_atoms`。整份配置的 SHA 由 Real 启动授权文件绑定，不另设第二套授权。

满足以下全部条件时，准入证书才把一个新增风险的方案标为识别订单（`identification=true`）：

- 观测、后验、全程路径风险和硬授权四项都已就绪。
- 方案只有一笔 Post，数量是交易所在该价位的最小合法手数，价格在本侧最优价上或其后（被动 Post-only）。
- 发布目录里有这条动作模板。
- 最坏退出成本（成交后该手数的维持保证金加退出储备）放得进实验预算里扣除已消耗和已预留后的余量。

识别订单豁免价值资格和动作资格，不豁免其余任何检查。动作在这些识别候选中按 QVI 排序选择。

- **提交时**：Core 按最坏退出成本建立实验预留，并记下当时的交易财富。
- **周期结束时**：订单终结、仓位回到零且没有活动订单，就按实际亏损扣实验预算并释放预留。这一步是状态的函数，重放结果一致。

识别订单不代表有经济优势。正常做市仍须所有资格（包括已识别的执行律）独立通过。
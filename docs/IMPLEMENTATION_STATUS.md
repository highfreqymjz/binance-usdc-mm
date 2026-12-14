# v1.0 实施现状、交接与持续改进

唯一数学：[FINAL_SYSTEM_DESIGN](FINAL_SYSTEM_DESIGN.md)（§6.4 RSI）。权威不变量：[SYSTEM_INVARIANTS](SYSTEM_INVARIANTS.md)。运维：[OPERATIONS](OPERATIONS.md)、[部署](../deploy/README.md)。本页是实际证据及剩余任务，不是第二份设计或部署授权。

## 2026-12-14 当前交接

最新条件续值、合成双边回放及真实成交审计见[经济优势分辨率](ECONOMIC_RESOLUTION.md)。东京限额验收仍未完成。

[主规范](FINAL_SYSTEM_DESIGN.md) §8 为唯一交付次序。[局部内核](LOCAL_KERNEL.md) 和 [高频经营](HFT_VOLUME.md) 为实施合同。以下线上记录取自基线 main 69ce040c 与东京旧 bf9c1cb0 同树。旧运行约 830 秒触发全局 OOM，记录峰值 1,653,886,976 B，模型安装 15，Control 安装和决策均 0。262,144 已 stage 不能代替定价。未重新核实当前线上账户或进程。该基线 Release 子集 82/101 通过，12 个 select 和 7 个连接器失败，尚未逐项归因。

### #407 首次退出与多分支配对（2026-12-14，未部署，NotVerified）

[测量与适用范围](ECONOMIC_RESOLUTION.md) 记录统一工作树的最新结果。冷启动买、卖和双边均有价格，效用差区间仍跨零。确定性扫单的选择与再次报价测试不能替代生产发布到真实账务的验收。

### #407 首次滚动发布与在线读取（2026-12-14，未部署，NotVerified）

基于 b2e8298e 和上一轮工作树中的局部原语。生产调用链为 State::release_from_facts → decide::exposure → publication::build → SharedOrdinary → moment_disposal / ordinary_moment_piece → residual::propagate → uniformize_grid_with → local::DualRow::step 或 one_exit。take_table 后通过 ControlSnapshot 安装，State::decide 使用同一读表器为每个可能库存比较计划与 Keep。

- 首发按允许报价侧的非空组合数给枚举首轮预留空间。双侧均可报时从三个合法候选开始，实际顺序仍受前一赢家、风险、额度、交叉和资源限制。普通图按完整计划一次登记权重，省掉二次查找。无资金事件的滚动段按初始支持及其首层后继数量调度，优先扩张有现金影响的分支。后继预算按数量计算，不保证遍历每个首层节点。续发参考上一次局部算子行数。调度分数只决定先算哪里，发布前逐行重新认证首次退出，依赖缺失行的入口保持 Unknown。
- 共享后段用前向标记算子的反向递推，一次计算多个入口。每行预计算空转、漂移和成交额。无后续跳转的出口用嵌入链解析消元，保留未离开时的时间边界现金及二阶交叉项。循环段采用有限时间泊松传播。一般齐次无限尾的 continuation 仍是独立验算接口，不能覆盖交易所时钟、资金费和日历终值。
- 滚动切换时，未完成的挂单或指令优先请求整个后段的条件现金证书。该证书可能很宽，不能推定已平仓。真有库存、清算和处置责任仍由原处置路径或证书覆盖。未获得证书时继续求解或拒绝。绝对日历仍完整处理各个资金切点。
- Maker 成交额以结算货币计，按同一真实事件行传播。截尾上界为每步最大预期金额乘省略层一阶泊松尾矩。滚动发布只存首次退出前的非负下界，续发时仅用于相同优势上界的未决候选排序。无证据、残差复用或信念误差非零时不推定额外成交额。非滚动窗口不拿不同期限比较。maker_floor 是 ReleasedMoments 可选字段，旧表缺省为空。旧二进制拒绝未知字段，混合版本回读未验收。
- 实时枚举对必定进入 pending 的 Post 用已发布价格和数量范围提前排除无法估值的分支。保留 Unknown 计数及额度、保护和最后发送校验。未达到严格正下界不发单。

**离线验收边界**　使用 engine_rig 的固定市场和账户事件。测试以实际资金期限构造 Mark 证据，使用 exchangeInfo 请求维度、WS 请求池、保护请求预留和已观测计数。缺少计数时验证窗口可用量为零且无经济命令。求解器累计准入上限为 1,998,577,664 B，不代表整机物理内存。无界对照测试在约 39 秒、975,968 KiB RSS 时人工终止，不能据此报告完整基线延迟或加速倍数。

复核入口为 verification/first_release.py，传入 cargo test --release --locked -p exchange-connectors --lib --no-run 生成的测试可执行文件。默认要求 Linux cgroup v2，双核亲和、200% CPU 配额、精确内存上限、零交换。--diagnostic 仅供其他环境诊断。报告 elapsed_ns 为求解调用耗时，fixture_install_ns 含测试数据准备至快照安装，decision_scan_ns 为搜索部分。多次新进程重复固定输入不能替代真实市场回放。仍缺东京等价宿主、完整数据、Watchdog、WAL、断流重连、持续超过 830 秒、跨资金边界的全机验证。不能据本项确认生产资格或盈利。

本轮 macOS ARM64 Release 非隔离诊断，100 个新进程重复同一固定输入，包含每次启动的全部样本。下表单位为毫秒。

|阶段|P50|P99|最大|
|---|---:|---:|---:|
|local_continuation_from_facts 求解|6.801|11.011|12.848|
|夹具准备至快照安装完成|103.108|127.386|127.884|
|决策扫描|0.779|1.204|1.226|

每次 294 个状态、价值表 82,976 B、累计求解器准入 1,108,876 B。测试子进程最高 RSS 10,780,672 B。候选域含 Keep 共 341 项，除 Keep 外只覆盖 3 项，包含 1 个配对。三项均未能判定优势符号，零项获证为正，未通过正优势至 Attempt 验收。不能以单一夹具的扫描延迟作为全量覆盖延迟。完整数据见 verification/first_release_macos.json。

工作区 cargo check --workspace --all-targets 通过。Clippy 完成，仍有警告。68 项内核定向测试和 3 项离线引擎链路测试通过。工作区库测试 302 通过、28 失败（mm-core 12 项、exchange-connectors 16 项）。原有请求窗口测试改为匹配当前 window_states 的零可用量合同，并验证没有命令和发送证书。正优势、部分成交和后续补单等案例仍未打通。

### 局部数学内核原语（上一轮，基线 b2e8298e，#407 部分实施，未部署）

- StageCut 保存 FIFO、未报告成交和命令相位的因子。提交时流式展开，合并后仍保存不同状态和现金的支持集。256⁴ 测试只取前三项，证明没有预建乘积，不能推断全遍历耗时或常驻内存。没有新的跨侧独立性假设，也没有从边缘分布推断共享延迟。
- control/local.rs 的 price 接受同一时间段的闭合局部行、归一化入口和已证明的条件终值。两层稀疏传播保留概率、现金一二阶原点矩和本方 Maker 成交额。泊松截尾分别约束三个量，连续流的单层二阶贡献可带符号。Precision 是尾误差限，实际区间还含输入与舍入误差。空间随输入局部行和边增长，调用者须先排除未建或被截断的行。日历跳变必须分段，不能把残单默认为零终值。
- continuation 只处理齐次、显式结清的后段，使用嵌入链存活概率和 Bellman 残差包住一二阶矩。无吸收证书、资源不足或残差未解返回错误。未来资金费、时变模型、清算及真实结清责任仍由上层提供。
- 现有价值读取已接入曲率下界。仅同一读取器、相同物理行、相同确定财富、无截断的单分支允许用已知现金差收紧优势。不同状态不推定协方差。现有生成器按实际 Maker 成交数量和价格记预期名义额，金额不进入效用。该量不等于账户实际滚动成交额或费率资格。
- 上一轮未完成生产验收。当时发布仍用原反向传播。price 和 continuation 已有确定性验算，尚未由生产调度按候选构建闭合子图并调用。共同观测窗口、跨段成交额、一般多分支配对、真实 Diff、东京资源峰值和首份价值发布仍待验证。

本地离线验证使用独立干净副本和锁定依赖。工作区全目标 cargo check 通过。mm-core 的 local、pipeline、decide、publication、generator、reward_moments、condition 和 phases 定向测试 66/66。覆盖六状态四种掩码、五个续接时点、连续流、自环、同后继异号现金、部分成交、拒绝无吸收后段、配对范围和预算不足。condition 和 phases 的两项测试修订了样本支持及区间内时间点，保留正概率下溢拒绝用例。

工作区 cargo test --workspace --lib --no-fail-fast -- --test-threads=1 在 b2e8298e 上为 286 通过、33 失败，本次为 297 通过、30 失败，失败集合无新增。剩余 select 11 项、逐仓部分减仓手续费边界 1 项、exchange-connectors 18 项。未运行实盘或东京压力测试。

### 阶段一现场取证与修复（2026-12-14，分支 claude/stage1-ledger-fence，基线 b502fcee，未部署）

只读取证东京 `mm-real@mm` 03:02 OOM 前后的 journal 与 runlog（进程 883784，空仓无单）：
- **检查点从未成功。** runlog 三次 `core_checkpoint_failed: missing field archived_trades`。`Ledger` 在归档为空时省略 `archived_trades`/`archived_cash`，`LedgerWire` 却要求这两个字段，检查点回读校验失败，只留下 `core.wal.ckpt…4325.tmp`。修复：缺省即空（写者自身的编码），未知字段仍拒绝；增加空账本往返测试。
- **Watchdog 无法接管。** Trader 被 OOM 杀后，Watchdog 连续 5 次报 `stale writer or insufficient fenced write window`，systemd 放弃重启。原因是取得 term 后，`run_stoppable` 重放 286 MB 无检查点的应急 WAL（每次 16–20 s CPU），期间不续租，6 s 租约过期，随后 `Driver::with_claim` 的 guard 拒绝。修复：新增 `Authority::reclaim`。在排他锁下，如果租约记录仍是本 owner/term，说明 acquire 从未改写过它，此时续回同一 term；被他人 acquire 后拒绝。过期期间不可能有围栏写。附测试。
- **OOM 根因。** 约 80 s 内 RSS 从 52 MB 升到 1.45 GB，之后十分钟停在 1.47–1.5 GB，MemAvailable 只有 110–160 MB，最后 `trader-learning` 的普通分配触发全局 OOM。原因是求解器准入可以用满整个 MemAvailable。修复：求解器准入、短缺判定和 `unreserved_memory_headroom` 改用 `solver_headroom` = 实测余量 − (Dirty+Writeback) − 本运行内单观测间隔“未经准入”的 RSS 增长峰值；入口队列仍用实测余量，以免重复计提而拒收私有流。runlog 新增 `unreclaimable_cache_bytes`、`unadmitted_growth_peak_bytes`。
- **初始乘积（LOCAL_KERNEL §2.1/§8）。** `StageCut` 只保存双侧因子（n_b+n_a 项），`stage` 惰性枚举乘积，逐项做即时应答后立即并入合并表，按真实类型逐项准入。原先同一乘积同时有 3–4 份（其中一份按 `(ModelState,f64)` 预留，实际是 `(ModelState,Interval,f64)`）。分支律、现金和误差不变。没有做低质量截断，因为现有 TV×已读值跨度误差对未读原子不成立。共同延迟条件化未做，因为 Core 没有跨侧联合相位信念。
- **未做。** 求解器预留随所有权返还（需要在每个 reserve 处加令牌）；6 s 租约与约 14 s 空档在本次现场没有复现，Trader 的 `lease_margin` 约 4.0 s、`driver_gap` p999 为 31–42 ms。

验证：macOS `cargo check`/`clippy` 和 `cargo zigbuild x86_64-unknown-linux-gnu.2.39 --workspace --all-targets` 均为 0 error、0 warning。**未运行测试**（本机限制），未部署。首份价值发布、恢复、内存边界均为 NotVerified。

|现有源码|真实缺口与负责人|
|---|---|
|M/control/pipeline.rs、publication.rs、value/reward_moments.rs|#407 取消全域展开，保留可验证矩原语，接入流式基准、联合动作、实际 Diff 和续值误差|
|M/joint/online.rs、X/model_lifecycle/public_learner.rs、learner/private_calibration.rs、learner/price_tilt.rs|#409 统一可见到达似然、未成交删失、乱序 FIFO、成交条件价格及下一决策归因|
|X/operating_report.rs 的成交额、费率与权益报告|#410 核对滚动资格、周份额、实际净收益，#407 接入共同窗量排序，#409 连续性。尚无达量证明|
|M/engine.rs、X/model_lifecycle/resource_pressure.rs、Watchdog 和 LedgerWire|#408 验证恢复和生产路径，#411 只删除证实重复的计算，保留风险责任与独立保护|

M 为 crates/mm-core/src，X 为 crates/exchange-connectors/src。#406 汇总。先记录每个真实阻塞原因及持续有效估值数。禁止通过实盘排查本可离线复现的错误。

### [#411 生产路径清理](https://github.com/highfreqymjz/binance-usdc-mm/issues/411)（基于 351a035a，未部署，NotVerified）

- 从条件证据到生成器，缓存只在锁内获取或替换共享快照。模型与条件链共享原始停留记录，借用事件模型时共享命令阶段、盘口与标记价格分布。旧求解失败只释放自身版本的预测缓存。按实际后继计算价格修正。无暴露只影响引用该条件的路径，截断或缺失的必要证据仍阻止估值。
- 从发布到决策，反向递推复用终端列，日历边界共享矩表。分支权重按需读取，决策和私有学习使用同一成交预测结构。
- `SharedOrdinary::finish` 的候选期限共用参考策略，生成器在选定期限后释放，只保留交付所需的物理坐标和统计值。每段重新认证，行号完全相同时复用投影。
- `uniformize_certified` 合并物理行到认证行、认证行到等价类的映射。发生等价合并时，原先为 N 个认证行和 K 个时间节点额外展开的 N × K 个 `RewardMoments`（每项四个 f64）已删除。未认证行仍为 None。该计数只描述被删的中间数组，不能换算为实测 RSS 降幅。旧读者仍可能持有表，跨采样的预算记录不能证明进程峰值。
- `QueueEntry::rest` 对入队前后各建一次 `PrintService`。净增加分支复用两份服务分布，净撤量分支按已知成交总量复用后半段分布。每个二项分布按实际生成的项预扣预算。单笔 N 手、服务概率为 1 时，后缀概率向量从 N + 1 项降至 1 项，起点 N 单独保存。拒绝分配时保留 Unknown，不截取部分概率重归一化。
- 从成交到反馈，只有连续成交区间能封存 FIFO 前缀。竞争写入后只保留归因身份、时钟与删失端点，旧元组在读取时转换。竞争命令列表确定为空后即可释放生存曲线。普通标签全部移除后，后续事件仍核对删失记录的结算，避免最后一次截断后无人再处理。原生结算缺失时不能把未决成交记作零。月度报告的逐笔核对留在离线端。
- `CommandCalibration::clock` 将 L 个本地延迟、C 个超时内通道样本、R 轮请求的 L × C × R 个临时原子改为按时间归并。C > 0 时堆至多 L × R + 1 项，另存 C 对概率增量及 R 个轮次权重。同一时间按轮次、本地延迟、通道样本和自有记录的原顺序累加。保留查询尾部概率及离散化误差。
- 命令评分按嵌套断点从粗到细逐个构造候选，借用已有断点。预算拒绝后不再构造后续候选。Hawkes 批次拟合用原始窗口统计数量，批次准备后只额外保留窗口起点的初始化事件。逐笔拟合仅供单元测试使用。
- 删除无人调用的终端减仓估值分支、账本换算和模型查询方法。实际退出估值仍使用可执行深度，已结算订单仍可从持久化索引恢复。
- `ControlSolver::solve` 中命令阶段评分原在时钟构造的预留退出后调用 Linux 内存检查，首个需要泊松表的评分可因缺失预留失败。评分现在单独持有预留，`PhaseLaw::sweep` 返回后返还该次临时分配，累计准入字节仍用于统计。单次断点读取只合并到目标阶段数。若无法继续合并，比较使用每组实际断点数，避免把两阶段错记成一阶段。
- `funding_horizon_from_facts` 按时间追加结算窗口，在最终经营期限处拆分。预测、签名证据和库存边界共享稀疏现金函数。删除了按库存格点数乘结算次数预扣的虚构稠密表，按结算记录、实际覆盖项和哈希缓冲计费。恢复时独立解码的现金函数仍须内容一致。
- `check_funding_domain` 先把当前窗口映射回表时间。比如原先排除的结算最早在 100 秒，处置截止为 20 秒，滚动 1 秒后映射到 99 秒仍不影响现金。若移至 20 秒或更早则拒绝复用。已定价的结算仍逐项核对身份、窗口和适用费率。
- `execution_obligations` 与 `Obligations::iter` 按订单身份合并旧单和改单。已成交 f、原总量 a、改后总量 b 的未决责任为 max(a,b) − f。撤单确认前仍持有旧责任，新订单独立计入。候选数翻倍只扩大下一次搜索范围。计划内和已有命令身份由 `Plan::validate_after` 一次核对，保留激活及发送复验。
- 模型复核时间沿用序列化字段 `expires_ns`。移除恒为无限期的检查，保留续值覆盖、资金日历、真实发送期限、授权、核账与保护责任。

清理前本地基线 302/330 通过，select 失败 11 项，连接器失败 16 项，另有逐仓费用边界差异（−21 与 −20）。该组与东京记录的子集不同。本轮原工作区通过 macOS arm64 与 Linux x86_64 的离线 workspace 编译检查（Linux C 依赖使用 Zig 交叉编译）及 `git diff --check`，未运行测试。尚无同版 Linux 峰值、旧读者释放、乱序重放、经济等价或持续正机会覆盖证据。

12 月 13 日的审计与逐仓现金边界推导可用 `git show 351a035a:docs/IMPLEMENTATION_STATUS.md` 查阅。空头强平回补价受限于价格包络的前提尚未证明，不能据此收紧资本边界。

## 生产流水线与证据分级

| 阶段 | 必须核对的证据 |
|---|---|
| 启动/恢复 | 部署 SHA、WAL/checkpoint、分池 request_waits、时钟、各 public/private feed/bridge、核账/真实权益、Deadman 保护 |
| 学习 | online exposure/updates、follower lag、公共/私有预测身份、实际成熟评分、同基续发、不因复核到期或旧 cut 停止 |
| 首份及后续价值 | control_installs、last_refusal/last_solve_error/solve_awaits、ReleaseMetrics.stages、baseline_valued、candidates_valued、exposure_complete、publication age 与交付 |
| 联合决策 | decisions、当前实际合法性、基准与完整候选、Q/A/B、预算/Unknown/数值不分辨/真实无优势分开；有证合法正机会须能产生 Desired，不保证任何时刻有机会 |
| 执行 | Desired→Diff→durable Attempt→ws-fapi→ACK/Effect、私有事实和命令未知核账；不使用普通 REST 自动重发 |
| 经营 | 实际 Fill/partial→库存→重评→合法补单，真实在簿覆盖及空档，真实现金与预测标签一次进入下一发布 |
| 安全 | stop/冷升级/故障接管与恢复，终端责任、真实保护、租约、账本与唯一发送者 |

按[主规范](FINAL_SYSTEM_DESIGN.md) §8 分阶段核对数学与协议反例、完整测试和目标机真实工作量/覆盖、cut→Diff P99≤5ms（项目 SLO，不是策略门，含排队），同时报告纯计算、WAL、send/ACK/effect、fill-to-refill、后台各阶段、CPU/RSS/资源。不能以少算/Wait/Unknown 冒充性能。缺现场证据 = NotVerified；不需证明盈利才能获准收集真实观测。获准经营后核对实际订单/成交/续发/学习闭环、实际经济研究独立判定。无授权不自动部署、发单、扩权；不新增审批层或 policy 文件，不为了验收强制报价。#408 与 #406 保留真实完成证据。

## RSI 持续改进（执行见最终规范 §6.4、#409）

内循环：已提交真实事实→事前冻结预测→实际成熟、一次评分→参数/遗忘及必要结构选择→价值影响/适用性→原子完整发布→真实下一决策。保留现任、可相容记忆及统计；候选对同目标同成熟样本 proper score，未成熟/断流/删失不是零。在线更新实际改变模型/价值消费者而不只是报表。禁止固定样本量、固定仓位/价差、强制探索、每参数新超学习器。外循环：维护者/AI 按 SHA 和实际问题提可证伪假设、先验评价口径、最小 PR、数学/确定性反例和实际测试、获准冷升级、前瞻新证据、保留/回退/继续取证。预测、数学正确性、性能、真实经营各自评估；无统计依据不得承诺正 edge。

从真实账本计算 PnL[a,b]=W_b−W_a−F_external；费/Funding、已配对价差、未配对库存及盯市、成交条件 markout、命令/队列、在簿/空档。多视界 markout 非可相加损益；公共 touch benchmark 不是严格可达收益上界。评价样本按真实依赖/生命周期/时间块、删失、同目标与模型版本、预声明假设和效应不确定性；有适用条件才用序贯检验，不硬编码500/2000或固定收益阈值。亏损或无报价不自动归因某个参数；先定位因果及证据，不保证改动后盈利。

## 每轮交接记录

在现有 issue/PR 记录 base→result SHA、实际部署身份、失败事实/时间窗/来源、首个阻塞与因果假设、相关公式/单位/生产消费者、最小改动、实际反例/测试结果、性能/资源/可估覆盖、真实预测及经济证据、删除项、PASS/FAIL/NotVerified、保留/回退/继续取证。历史由 Git 保留；本页仅维护最新状态。无实际证据不关闭未完成 issue；不要求所有 P1 研究完成才验证首单。

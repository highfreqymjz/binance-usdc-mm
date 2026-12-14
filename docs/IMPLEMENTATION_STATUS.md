# v1.0 实施现状、交接与持续改进

唯一数学：[FINAL_SYSTEM_DESIGN](FINAL_SYSTEM_DESIGN.md)（§6.4 RSI）。权威不变量：[SYSTEM_INVARIANTS](SYSTEM_INVARIANTS.md)。运维：[OPERATIONS](OPERATIONS.md)、[部署](../deploy/README.md)。本页是实际证据及剩余任务，不是第二份设计或部署授权。

## 2026-12-14 当前交接

[主规范](FINAL_SYSTEM_DESIGN.md) §8 为唯一交付次序。[局部内核](LOCAL_KERNEL.md) 和 [高频经营](HFT_VOLUME.md) 为实施合同。以下旧分工、旧门槛及旧代码结论只作历史取证。以下线上记录取自基线 main 69ce040c 与东京旧 bf9c1cb0 同树。旧运行约 830 秒触发全局 OOM，记录峰值 1,653,886,976 B，模型安装 15，Control 安装和决策均 0。262,144 已 stage 不能代替定价。未重新核实当前线上账户或进程。Release 子集 82/101 通过，12 个 select 和 7 个连接器失败，尚未逐项归因。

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

## 旧审计基线与历史结论

2026-12-13 UTC，代码审计基线 `b06713d2289418aea03874d4449d94a21369caac`（#903）；交接期间 #904 合并至 `0a3b46979e1d0103334957c57d42124e0c628d2f`。产品 1.0.0；内部 STATE/MODEL/SNAPSHOT/ONLINE_STATS/WAL/配置版本以当前源码及二进制 versions 为准，独立兼容语义，不统一重置。冷升级保留真实账务与未决责任，兼容统计尽量保留，确不兼容的状态按真实格式规则归档。合作者每次先核对 main、部署 SHA 与配置身份，不把本页审计基线当当前运行版本。

**未取得最新实盘资格证据。** #897、#898 PR 报告 workspace cargo check 通过，#900 报告 cargo check 通过，#899/#901–#903 报告 bash -n 通过；最新完整 workspace 测试、稳定发单/补单/递归反馈尚未验证。旧夹具 liquidationFee 的修复及长用例仍须实际测试。代码合并不代表生产链完成，更不证明盈利。

## 生产价值链（现状）

真实 cut → `Engine::local_continuation_from_facts` → `release_from_facts`（冻结模型的条件分区随模型一次确定）→ `ProductionLaw::from_model` → `decide::exposure` → `publication::build`：

1. **普通段 [t,H)。** 采用有限承诺参考策略（`reference::committed_reaction`）。
   - 生成元逐转移检查双侧剩余成交势函数 P_b=max(R_b,R_a−q,0)、P_a=max(R_a,R_b+q,0)（`joint_fill::State::commitment_potential`）。
   - 库存吸收反应（`reference::absorbing_reaction`）的数量取库存信念的下确界，并截至 LIMIT 过滤与 Mark 价格带内。
2. **扩展与首次退出边界。** 扩展按 h·ΔV/ĉ 排序（h 为可达质量启发）。
   - 未展开行由 `committed_boundary` 认证：Maker 成交总量受 P_b、P_a 约束，费用分列，资本含吸收单。触发的逐仓强平（逐仓且不自动追加保证金时）按 q=0 包络 − E_X − Funding 上界给出有证下界，证明见规范。
3. **吸收续值 [H,T)。** 使用 `release::AbsorbingContinuation`：只保留不超过已见 |q| 的合法被动减仓 Maker 单。|q| 不单调（撤单生效前仍可能成交），路径有界性来自承诺势函数；在完整生成元状态上运行，不是带认证误差的低维投影。
4. **处置 [T,T_g]。** 使用 `release::DisposalPolicy`。
5. **视界 H。** 由 `publication::build` 选定：普通段生成元只在 `bridge_ns` 上限构建一次（`SharedOrdinary`），各候选 H 只重算切换、续值与传播；优先认证全部基准状态，再比较覆盖质量与起点误差，保留其余行的 Unknown。每个普通段同时发布 r_H=e^{HL}g（`ReleasedMoments::unresolved`）。
6. **矩传播与读取。** 累计现金一、二阶矩均匀化（`value::reward_moments`）。
   - 首次退出使用条件现金矩，价格移动计数受冻结时钟支配。没有实测首份或持续发布证据。
   - 方案 C 按真实正财富读取二次下界与 Jensen 上界。A1 共享相对事件模板，绝对经济行仍分开。五系数同态、未来可用余额、强平与迟到成交仍须验证。本轮未编译、未测试。
7. **决策。** 在 cut 的共同真实财富上读取效用区间；即时成交现金按 m₂′=m₂+2c m₁+c² 并入；B=Q̂(a)−Q̂(a₀)−ε_a−ε_{a₀}，先要求 B>0，再取最大。

不存在于生产中的结构：财富坐标、WealthKey、财富插值、Schur、居中求解器、条件分区全量重解与 refine 循环、发布内策略迭代、独立 Learner/Shadow 进程、回测与模拟成交。Trader 进程内的在线学习（`control-learner.json`、`public-learner.json`）仍有生产消费者，予以保留。


## 已完成的代码接管与已知现场故障

- #896：分池启动、真实 WAL/请求计数、首份发布/基准优先、正常财富复用、短 H 重试、资源准入改进；未知计数不给额度，429/418/保护维持真实语义。
- #897/#898：普通同基参数持续更新，候选可共享相容驻留点，首份发布不被普通参数变化中止；模型/价值配对切换；复核时间不再直接决定生产模型有效域的主要路径；测量续发 H−t≤solve+delivery、实际交付预留、联合候选支持覆盖；当前 T=t+2·lead 是调度提案，由证据约束（lead=0 冷启动仍可能过长）；T_g 按候选资金可达域和处置估计；Funding 只是上界。新时钟证明重新核对定价窗口，不以旧证明刷新时间无条件废弃求解。剩余复核时间误用由 #904 修复，需实际回归验证。
- #899–#903：旧无 receipt/异常失败实例升级、恢复市场记忆后的 prehistory cut、应急 WAL retention/checkpoint、接管交还及租约等待已逐次修复实际错误。正常路径有源码实现，异常中断及再执行仍须验收。
- #904：剩余 review 生产门清理、每次 handback 重新验证应急 head 与成功分支租约等待。PR 报告 workspace cargo check exit 0、0 warnings，无测试；源码抽查确认驻留提升及 host model_available 的过期门已移除，实际恢复/首份发布仍需核验。
- #905：ingress overload 的现场原因（东京 53432b40，2026-12-13 05:37:42 UTC）：三条公共连接与私有流同时过载，退出前窗口 RSS 182 MB、MemAvailable 1.33 GB、PSI memory 0、CPU 空闲 614/1443、steal 2、236 事件，不是到达率超过处理能力。行情队列份额原取实测余量减求解器预留，预留是长求解期间临时缓冲估计的累加，到求解返回才释放，把份额压到队列自身字节的一半。现改为只按实测余量（过期或内存压力样本仍排除）准入，求解器消费者不变。cargo check exit 0、0 warnings，Linux zigbuild exit 0，无测试；须新部署回归核验。observer/publication lag（旧发布 22821 条）未单独定位。
- 2026-12-13 东京现场（发布 cc58fd1f→1d771c81→f318d730，每次运行数分钟，空仓无单，均已干净停机）逐个暴露并修复首份价值发布前的阻塞：#907 启动顺序（Watchdog 见租约过期即接管，先启 Watchdog 使 Trader 被拒；现先启 Trader，持新 term 或已停止后再启 Watchdog）；#908 求解计时只取交付新 control 的求解（被预算截停的 10 ms 求解曾成为下一次预算，4957 次求解 0 次安装）；#909 已停实例从 journal 取最后一次调用身份；#910 删除账户查询暂停市场模型（空 history 页每 1.5 s 使记忆从静止重形成，145 次/4 分钟）并逐项命名价格响应校验失败；#911 same_command_parameters 不再比较随每条行情变化的公开队列撤单律（每个切面重建并切换模型，580 次/3 分钟）。#911 已合并未部署。冷启动时价格响应因卖方主动成交尚无归因价格变动证据而 Unknown，属实际证据不足，待数据积累核验。首份价值发布仍 NotVerified。
- 2026-12-13 后续（main 9c1e94dc，东京最后运行 07:39–08:11 UTC，空仓无单，已干净停机）：#911 部署后模型空转消失（30 分钟 17 次安装）；#913 Core 换代不再以复核时间拒绝新记忆基模型；#914 联合价格响应档逐项命名失败条件。当前首份价值发布的阻塞是价格响应数值识别：30 分钟内始终 "a mean price jump has no standard error (at most one effective event)"，学到的遗忘率为 0（权重不衰减），但成交冲击统计随市场基（含 mark bins、imbalance 特征档数）改变而整体清零，需要查清有效跳动事件为何不增长。另有两个待修：等待价格响应时求解每秒约 4 次重跑（Dependencies 某项频繁变化），一个核接近满载，持续消耗突发型实例的 CPU 额度；“channel 0/1 joint class” 无效的具体条件待 #914 输出。
- 2026-12-13 晚（main fb2c062a，东京 11:19 UTC 干净停机，空仓无单，全天未发单）：#916 联合价格响应档的触及/跳动改为按每笔对齐成交计数（多档扫单的标记曾超出触及权重），学习缓存升至 trader-learning-v19；#917 批量 Hawkes 似然不再每批克隆记忆、质量每律一次（perf：学习线程约三分之一在 malloc/free）；#918 状态新增 official_mark.trade_attribution 归因计数；#919 内存压力改为 cgroup 边界或 memory.events 增长，几毫秒 PSI full 停顿不再打断求解。09:11 运行中归因正常（867/796 节点）且价格响应通过，随后被内存压力判定挡住（#919 修复）。10:47 起的运行中公开条件覆盖大部分时间关闭（40 分钟仅观察 164 笔成交，uncovered_updates 252/562，receive_clock_regressed 持续增加），价格响应停在“at most one effective event”。主要剩余问题：(1) 公开覆盖为何频繁关闭；(2) 公开批量拟合在 2 vCPU 突发型主机上持续占约一核（上一进程 96 分钟消耗 113 分钟 CPU，峰值 777 MB），steal 升至 12%，11:15 出现一次 Watchdog 心跳过期——容量问题须先于长期运行解决。首份价值发布仍 NotVerified。
- 2026-12-13 云端代码轮（基于 main bbad79c2，未部署，东京仍为 11:19 UTC 干净停机状态）：(1) 公开覆盖频繁关闭的源码原因：轻量账户核对（`auto_recovery`，账户健康 TTL ≤5 s，每 1.5–5 s 一次）提交无事实的 `recovery/account_refresh` 帧，exchangeInfo 刷新提交仅含 AuthorityObservation 的帧；`LearningReceipt::from_history` 把它们当作公开收据，metadata 排除使门控结束公开条件段，同时中断 Official-Mark 并丢弃未完成的成交归因节点。1 s 标记价格下约一半的相邻对跨过一次核对，与现场 uncovered_updates 252/562 相符。现在这两类纯元数据帧不再进入公开 Learner；公开源及带市场事实的恢复历史照旧，各公开流缺口仍由各自游标识别。预期同时缓解价格响应“at most one effective event”（归因节点不再每几秒被丢弃），须现场核验；若仍卡住，查 `trade_attribution.basis_resets`（换市场基时成交冲击统计按设计清零）与学到的遗忘率。(2) 批量 Hawkes 似然：律与记忆的校验每次似然只做一次，means/衰减因子复用缓冲，基线只在协变量变化时重算；浮点运算与顺序不变，似然逐位相同。风险：覆盖恢复后窗口观测量增加，单次拟合成本随之上升，部署后须看学习线程 CPU 与 steal。两项均只跑了 cargo check（0 error、0 warning），未运行测试。
- 2026-12-13 首次完整 workspace 测试（云端 4 核/14.3 GB cgroup v1，main e6f13a99，release）：mm-core 209 个单元测试中 select 5 个失败、其余逐个隔离均通过；其中 4 个（good_queue_keeps、canonical_rows_value_every_lots_of_a_side、amend_sizes_stop_at_the_capacity、legal_exhaustion_ends_the_search）是测试读取实时决策的 `valued`，而实时决策（send_now）只保留基准与最优并跳过被支配方案（c2a640e 流式选择及之后的支配剪枝）。现改为覆盖类测试走发布自身切面决策（send_now=false，保留全部方案），legal_exhaustion 读 `valued_count`；生产代码不变。real_fill_refills_and_resizes 自 35d3f33 前即失败：价差内买单的经济 BBO 重估只在零延迟应答分支（pipeline 中的 `(0, Post|Amend)`）进入，夹具走延迟应答，102 与 100 同为 0.0040；夹具与模型口径待定，未改。exchange-connectors 113 个中 13 个台架测试（engine_rig、protocol_counterexamples、capital_rig）在发布构建中耗尽内存：`publication::finish → disposal → moment_disposal → build_reward_rows` 的生成器单场景超过 100 万个物理状态、RSS 超过 13 GB；资源观察器只读 MemAvailable 与 cgroup v2，看不到本机 v1 上限，故被内核 OOM 杀死。另有 2 个断言失败（a_release_with_another_operating_end_is_refused 得到 "invalid local continuation evidence"；live_equity_and_free_margin_bound_the_funded_domain 得到 "risk mandate incomplete"）待查。**重要风险**：发布求解的联合状态空间在台架场景已超 13 GB，东京约 1.3 GB 可用时首份价值发布可能因内存在完成前停止，部署后须直接看发布阶段的拒绝原因与 reserve 拒绝计数。
- 2026-12-13 全系统审计轮（基于 main e6f13a99，未部署、未运行测试，只做 cargo check/clippy）：(1) `receive_clock_regressed` 的源码原因：Trader 自身提交的恢复/历史查询帧（`recovery/history`、对账检查点等）盖的是提交时刻服务时钟，而 ingress 队列中仍有更早接收的公开帧；这类帧进入公开 Learner 后把 `last_receive_ns` 推前，下一条排队的公开帧即“回退”并结束整个条件段（同时打断 Official-Mark 与成交归因）。现在非公开源帧若未改变公开窗口读取的任何输入（订单簿身份、Official Mark/reference、公开游标、配置），不再作为公开观测，与私有帧一致；自身挂单变化仍由下一条公开收据的 own-display 门处理；确实改变公开输入的帧照旧进入并按原规则断段。(2) 公开批量拟合占满一核：拟合被拒后只要多一条记录就立即全量重拟合，而每次预算等于窗口跨度。现被拒后须等新记录数不少于被拒拟合读过的记录数（`refit_at`），总重拟合成本不超过最后一次的 2 倍（几何级数），窗口照常收集、不丢记录；换档/采纳时清零。(3) 等价格响应时求解循环：拒绝为“at most one effective event”时（`Awaits::PriceResponseEvents`），只在新归因节点或基底重置（`impact_evidence`）或参考状态变化时重解，不再因参数、财富或每秒 Mark 回执重跑同一拒绝；其他价格响应拒绝保留原触发。未解决：Watchdog 一次 “invalid type: null, expected f64 at column 490442” 崩溃（NaN 被 serde 写成 null）需现场文件定位具体字段；换基时成交冲击按类别累计统计仍整体重开（需保留原始打印才能重分箱，属结构改动，待证据）。以上均 NotVerified。
- 审计轮续（同分支，未部署、未测试）：(4) Watchdog “invalid type: null, expected f64” 的机制：serde_json 把 NaN/±inf 静默写成 null，持久记录或检查点可写不可读，恢复与 Watchdog 无法越过。新增 `mm_core::finite::check`：Core 提交事件（应用前，状态不变）、`Encoded::of`（后台编码模型/control）、`Journal::append` 与检查点写入前拒绝非有限数并给出字段路径；模型/control 安装拒绝按既有软路径记录并重试，Trader 不退出。已核对发布结构（`ReleasedMoments` 等）本就校验有限，正常记录不受影响；产生 NaN 的具体字段仍待现场拒绝信息。(5) 冷启动视界：首个 control 交付前 lead=0，T 曾取证据终点（可达数小时）。采用维护者本地实现（同步入本分支）：无安装时以实测下单+撤单确认周期与本 cut 已付成本为尺度，删失尝试只给出覆盖不足下界（`insufficient_cover_ns`），不成为实测续发成本；本轮自拟的翻倍方案因重复而未保留。核对未改：`Dependencies.wealth` 触发保留（参考财富剪枝的行在财富上升后需重解才能恢复覆盖），空仓不抖动；(6) Trader 启动期（WAL 回放与学习恢复先于取租约，Watchdog 在其取得新任期后才启动）的保护空窗：只在交还时应急账本仍有仓位/挂单/未结命令时有敞口。启动期由独立线程续约会让卡死的启动无限持有租约、Watchdog 永不接管，不采用；改为交还前 `wal-exposure` 读取应急账本末态，非零即拒绝交还并由 EXIT trap 重启 Watchdog 继续其授权退出（撤单、reduce-only），直至归零后交还。(7) 执行链核对：决策绑定（模型/control/纪元/执行签名/复核期）与被取代决策处理语义一致，未发现缺陷；资本合法域与财富正性仅静态核对，未发现可确定缺陷，小额账户覆盖与持仓后重解频率须现场证据。
- 审计跟进（维护者四点）：(a) Ingress 字节准入：观察读数仅过期（观察线程未运行）时沿用最后一次实测的队列总额度，真实内存压力仍给 0；原先过期即 0 会拒绝私有记录并停机。(b) 非有限数：带预编码值的事件（模型、control、决策、服务响应）只经 `Encoded::of` 检查，不在事件线程重复遍历 2 MB 模型；行情帧无浮点字段，遍历不分配。Core 检查点因非有限数失败是软失败（`CoreCheckpointFailed` 附字段路径）；学习器检查点同样拒写，保留上一份可读检查点。产生源尚未静态确定：已排除 Funding 预测/现金（有校验）、EM λ（被区间判定挡住）、遗忘率比较（per_second 有限上界）；首次出现时拒绝信息会给出字段路径。(c) 冷启动前进性：见下条更正（`pace_infeasible` 已撤回）。(d) 重拟合成本界更正：Σc(n/2^k)≤2c(n) 仅当 c(n)/n 不降；次线性时为 c(n)·⌈log₂n⌉。全量拟合只用于热身、试验拒绝或深度档数改变，采纳后由递归在线滤波学习。
- 第一步数据/资源/后台前进性（12-13，现场只读取证后修复，未部署，NotVerified）：
  - 事件律阶段 7.1 s 的根因：成交量标记分箱宽 1–5589 手，`condition_rows` 对 3015 个停留点 × 2 通道 × 每一手各算一次后继叶（约 3.4e7 次强度计算）。强度对增益 g 仿射、g 对手数严格递增、叶为不相交凸盒，故每叶原像为一段区间：`successor_runs` 用倍增+二分求精确分段，`trade_transitions` 取所有点分段与分箱边界的公共细分，按区间汇总通量。逐手分布与旧实现相同（新增逐手等价测试），消费端逐手展开总量不增加。
  - 后台单线程：Fit 在每次目标函数评估之间就地执行排队的 Solve/状态写入（Fit 优化状态原样续接），嵌套 Solve 的 CPU/墙钟从 Fit 计量中扣除；Solve 不再在约 10 s 的 Fit 之后才开始而耗尽自身预算。
  - 入口字节预算去掉固定 1/2 分配：私有证据（不可丢弃）可用全部实测余量，公开流只用私有流实测峰值预留之外的部分。
  - cgroup v1/v2 余量按工作集（usage − inactive_file）计，页缓存不再被当作已用。
  - 阶段普查：`ReleaseStages` 增加事件律耗时与条件链规模（停留点、分段、叶、成交/衰减转移），失败信息同样带出。
  - 删除无消费者、恒为 Unknown 的 Official Mark `qualification` 状态文本。
  - ws-fapi：静态核实普通 Post/Amend/Cancel 只走 ws-fapi、保护走独立 REST、无自动重发；现场决策数为 0，反馈链未实测。
  - Solve 可续接：`PredictionMemo` 按律身份（模型 SHA、价格响应、Mark 更新统计、tick、分区）跨 pass 保留每个物理状态的事件预测，超时 pass 已展开的状态下次直接读取；律变更即替换，pass 遭内存拒绝即释放。成交转移中与状态无关的部分每律只解析一次（`TradeResolutions`）。CatchUp 回放同样在每条操作间让出给排队的 Solve。
  - Mark 覆盖缺口分因计数：条件不可用 / 连接或 epoch 变化 / 同源间隔达连续性上界。学习检查点 v22。
  - 05:37 私有队列过载根因：该版本（ec42cb2e）把几毫秒 PSI 停顿判为内存压力，压力下入口预算归零，三条公开连接与私有流同时被拒而停机。现在压力下私有流保留其实测峰值，公开流为 0；过载故障信息带出预算状态。
  - NaN：现场状态中的 null 均为 Option 字段，未见 NaN 证据。
- 去兼容（12-13）：删除只为读取旧持久数据存在的默认值与旁路——学习统计（`candidate_exposure`、`post_refusals`、`pseudo_square`、`refit_at`、`fit_read`、`mark_discount`、Official Mark 联合和/触价/数量权重）、模型（`added_lots`、`level_seconds`、`reached`、`censored`，价格响应 `unresolved_quantity_weight` 改为必填 f64，数学等价：未表示权重本由 `total_weight_upper` 计入未解析）、账本（`managed_order_generation`、归档表）、执行信念 `odds_by_cut`、发布统计 `stages`、状态报告字段、`ReleasedTable::rolling`，以及公共候选 31→32 的旧版本读取。相应版本：STATE 223、MODEL 63、SNAPSHOT 130、学习检查点 v21；旧文件按版本明确拒绝并重学，不默认填充。交易所报文与运维配置中的可选字段（缺省即“未提供/未配置”）不是兼容层，保留。
- 滚动发布与内存核账（12-13 现场 OOM 后）：`f983c904` 启动约 85 s 后 Trader 被全局 OOM 杀死（学习线程匿名 RSS 1.6 GB，停于首个事件律 deadline 之后的下一次尝试）。原因：求解内存准入只逐次比较单次请求与余量，不累计保留缓冲。修复：同一观测代内累计全部求解准入，下一观测按实测余量重新起算（`resource_pressure::check_solver_memory`）。经济视界改为一个实测命令周期后，计算 deadline 仍等于 T−交付预留，首份发布必然超时；现按 FINAL §时钟与视界 实现滚动剩余时间发布（`ReleasedTable::rolling`、`LocalContinuation::table_ns`/`calendar_shift_ns`、`publication::build` 不再把计算耗时计入 H、`State::check_funding_domain` 以表时间平移当前结算窗口），并以实测内存余量约束行扩展（`SolverWork::memory_left`）。仅编译检查（macOS 与 Linux 交叉编译）；首份发布、持续服务、CPU/RSS 与真实决策前进均 NotVerified。跨调度片续接、FSP 目标导向细化未实现。
- 价值前进性与首单（12-13 现场取证后）：东京 `c2de16fb` 冷升级后模型已装 19 次、control 0 次；`last_refusal` 为 `inventory solver resource admission stopped: publication deadline`，后台学习线程单核满载跑同一求解超过 9 分钟，RSS 258 MB（非内存爆炸）。更正：求解在给定预算内扩展行直到预计收尾成本占满剩余时间，失败尝试的成本就是其 cover，`pace_infeasible` 的 Δc≥ΔT 判定前提不成立，已撤回；cover 只在截止类拒绝时翻倍，拒绝附 `[cover, attempt]`。失败求解现保留阶段成本：事件律、决策暴露（点数/候选数）、共享普通行（耗时/适用期/暴露点/候选）在拒绝中写明，复用 `last_refusal`。现场拒绝不带阶段后缀，说明截止发生在 `publication::build` 分阶段之前（事件律/暴露枚举/共享行构造），下次部署后据此定位；处置生成元百万状态（#924 台架）未在现场证实。同一后台线程串行执行 Fit/CatchUp/Solve，长求解期间公共拟合排队。首单：Core 历史 0 笔命令，Post 拒绝份额原为 Unknown（`phases.rs` 拒绝估值）。GTX 穿越（-5022）由生成元在到达时按经济 BBO 机械解决，原校准又把它计入拒绝份额（重复计数），现只计残余拒绝；首个残余拒绝前按交易所规则与本系统 Send 前检查取结构零（`StructuralNoPostRefusal`，状态写明假设，首个残余拒绝或发出后放弃即结束），与 Cancel 同构。数学说明：残余拒绝份额 θ 完全不可识别时，Post 在 θ=1 处与 Keep 同值，B_robust=inf_θ[J(a)−J(a₀)]≤0，无论如何不能证明正优势；结构零依赖上述协议排除，由首个反例证伪。统计迁移：公共候选 31→32 只改在任简化律的簿记，参数/证据/评分语义不变，31 直接沿用；其他不可读版本只丢弃公共候选并从保留窗口重拟合，窗口、Official Mark、价格响应与全部私有统计保留（原先一个版本号使整个学习检查点作废并从 WAL 重建）。#924 `real_fill_refills_and_resizes`：延迟应答下价差内报价在生成元安装时改经济 BBO，库存重估经 x 增量进入价值行；测试夹具以固定值表代替生成元，只在立即应答支重估，属夹具口径，不是生产缺陷（NotVerified，待测试机）。未完成：有证低维库存/处置续值、候选驱动 Anytime FSP、跨参数增量矩传播仍未实现，降低每模型秒传播成本须先取得上述阶段成本；NaN 源、c(T) 实测仍 NotVerified。
- 旧 c6e7ec69 约4小时：313 次模型安装、0 次 control installs，拒绝为 published model is past its economic domain；online exposure/updates=0，学习切面落后约6100条。e0787a05：575 次 switch，market memory has no prehistory cut at its formation cut。随后实盘 ingress overload 退出、Watchdog 接管；#901 修复的是停止/更新，不是吞吐原因。#903 修复此前旧 writer lease 尚未过期的恢复拒绝。均为历史版本现场证据，必须以新部署重测。
- 无独立 Learner/Shadow、回测/模拟成交、财富网格、Schur/居中传播/发布内策略迭代；进程内 learner/public_learner/private_calibration 与已有状态/诊断实际服务生产，不能按名称删除。

## P0：合作者工作顺序（不需要新架构）

1. [#409 工程、吞吐和 RSI](https://github.com/highfreqymjz/binance-usdc-mm/issues/409)：锁定真实运行 SHA，读现有 status、model_lifecycle.json、control-learner.json、public-learner.json、runlog、systemd journal；查第一个实际失败依赖，先解决 ingress overload 和 observer lag。测量到达/处理速率、积压时间、Core apply/Book/FIFO/WAL、哈希/编码、核账、前后台 CPU/steal/RSS；仅删除重复工作、无关门或实行保留真实语义的合批，不丢行情、不扩大缓冲掩盖积压。核对公共 scorer 的实际前瞻暴露和更新、连续事件覆盖、模型恢复后的证据切面。验证 #904 对 `learner.rs` held.expires_ns 限制 stays、`host.rs` model_available 等消费者的修复无回归；排查其他真实误用。保留真正覆盖/保护/合法性。
2. [#407 数学与首次价值](https://github.com/highfreqymjz/binance-usdc-mm/issues/407)：沿真实 local_continuation_from_facts→release_from_facts→exposure→普通生成元→处置→矩传播→编码/安装。ReleaseMetrics.stages 及现有拒绝原因定位瓶颈；基准及至少一个完整非基准合法候选优先，保留资源完成传播/交付。无实测 lead 时避免以 Funding 日历充当数小时经济视界；同一求解器资源可行提案与有证终端责任；不为挑正 B 改目标/终端。统计 review 不等于 T/H，T_g 估计不保证结清。检查联合候选的 stage/财富/误差而非仅行覆盖。正 B 与 Unknown/合法域/未搜索分别报告。
3. [#410 经济责任](https://github.com/highfreqymjz/binance-usdc-mm/issues/410)：真实动态权益决定资金合法域，逐交易/费/Funding/外部资本流核对；现金 atoms 必须按配置实际单位转换；不固定金额/比例、不强制用满、无手工 T/T_g 日期。区分实际资金拒绝、未来净损失与条件矩证书缺口。
4. [#408 真实验收](https://github.com/highfreqymjz/binance-usdc-mm/issues/408)：确定性 production fixture 正机会→Desired→durable Attempt（无实际网络发单），合法负机会/Keep、双侧、撤改单在途、部分成交/补单、隐藏成交、结算和费用。目标机执行完整 workspace check/test/release（维护者此前本机不跑测试，安排获准 CI/其他机器）。获准经营再验证真正 WS Attempt→ACK/Effect→Fill→库存→补单→反馈。保护恢复用本次停机 receipt、最新 verified WAL head/checkpoint、真实写入租约和唯一写者；#904 已实现每次交还重核 head 及成功分支租约等待；实测 handback.pending 失败后 Watchdog 再写、所有完成/恢复分支；不能仅凭旧报告、文件存在或保留 checkpoint 即证明结清。中断/断流/异常退出都须验收，保持账务和责任。
5. [#411 真实遗留清理](https://github.com/highfreqymjz/binance-usdc-mm/issues/411)：按生产消费者和 profiling 删除确认冗余/无依据硬编码、失效的旧版本语义；不得为清理重做结构。每项注明替代/删除依据、反例、兼容性、测试；现行总协调 [#406](https://github.com/highfreqymjz/binance-usdc-mm/issues/406)，旧 #485 已合并关闭。P0 数据/故障与 A0 并行，必要精确约化及 A8/A10 可在闭环前做，不把长期研究加入上线前置。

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

阶段一生产资格：数学与协议反例、完整测试和目标机真实工作量/覆盖、cut→Diff P99≤5ms（项目 SLO，不是策略门，含排队），同时报告纯计算、WAL、send/ACK/effect、fill-to-refill、后台各阶段、CPU/RSS/资源。不能以少算/Wait/Unknown 冒充性能。缺现场证据 = NotVerified；不需证明盈利才能获准收集真实观测。阶段二获准经营：实际订单/成交/续发/学习闭环、实际经济研究独立判定。无授权不自动部署、发单、扩权；不新增审批层或 policy 文件，不为了验收强制报价。#408 与 #406 保留真实完成证据。

## RSI 持续改进（执行见最终规范 §6.4、#409）

内循环：已提交真实事实→事前冻结预测→实际成熟、一次评分→参数/遗忘及必要结构选择→价值影响/适用性→原子完整发布→真实下一决策。保留现任、可相容记忆及统计；候选对同目标同成熟样本 proper score，未成熟/断流/删失不是零。在线更新实际改变模型/价值消费者而不只是报表。禁止固定样本量、固定仓位/价差、强制探索、每参数新超学习器。外循环：维护者/AI 按 SHA 和实际问题提可证伪假设、先验评价口径、最小 PR、数学/确定性反例和实际测试、获准冷升级、前瞻新证据、保留/回退/继续取证。预测、数学正确性、性能、真实经营各自评估；无统计依据不得承诺正 edge。

从真实账本计算 PnL[a,b]=W_b−W_a−F_external；费/Funding、已配对价差、未配对库存及盯市、成交条件 markout、命令/队列、在簿/空档。多视界 markout 非可相加损益；公共 touch benchmark 不是严格可达收益上界。评价样本按真实依赖/生命周期/时间块、删失、同目标与模型版本、预声明假设和效应不确定性；有适用条件才用序贯检验，不硬编码500/2000或固定收益阈值。亏损或无报价不自动归因某个参数；先定位因果及证据，不保证改动后盈利。

## 计算优化现状（最终规范 §4.4；非全部上线前置）

- #407 / #409 本地 A8、A10 改动以 4a16e136 为起点。首发按完整支持取前缀，后台扩展，实时已证正优势可提前决策。旧表仅参与排序和普通段残差提案，当前生成元逐分量复验后复用或局部重算。观察 residual_rows、候选覆盖、PositiveBoundReached 和实际发布记录。
- 尚未验收。前沿增广现金量仅用于调度，未实现一般带符号首次退出净通量认证。未跨切面保存全部生成元和处置计算。未编译、未测试、未部署，尚无首份可读发布、连续更新或净资源节约证据。
- 新记忆基残余历史：同基共享充分统计，真正新基底的预热 -ln ε/β_min 只是衰减因子，不是遗漏历史幅度证书，需有依据的残余界，否则受影响估值 Unknown；不设人为固定预热。
- 有证低维库存续值、严格首次退出概率、H 增量共享、收紧 Mark 现金支持、真实部分清算规律、联合候选有证区域剪枝：当前仍是完整生成元续值、可达质量排序启发及实际覆盖内直接枚举；只按真实 profiling/经济/预测证据推进，不恢复 Schur/独立求解器或发布内策略迭代。
- 数值/调度参数来源逐项说明（交易所/账户/所有者明确边界、数学及单位/精度、实测资源、前瞻统计）；真实协议超时/租约/限额、测试常数与策略阈值区别。无依据的数不能入生产，不为每个参数增加自动调参层。

### 2026-12-13 算法收敛状态（04231d35 / #925，仅文档）
A0 部分失败计时已实现，完整普查、cgroup v1/v2、可续接调度未验收；A7 仍线性查找；A1 绝对价格、已有代际规范化，价格商/五系数未实现；A2 已有奖励矩均匀化，降 Λ 及零速率修正未实现；A3/A5 已有 terminal 结清吸收，其他精确擦除及随机剩余时间块复用未证；A8 已有基准优先、完整支持/边界框架、部分剪枝，增广目标对偶及完整候选渐进细化未证；A10 已有同切面共享/同基模型复用，跨参数增量未实现；A6/A4/A9 按热点，不强制全部完成。#924 云端 13 rig OOM、百万行/RSS>13GB；#925 前一东京 c2de16fb 19 model/0 control、单核97%超过9分钟/RSS258MB，不能混同。#925 cargo check 通过，无测试/部署。无新速度、内存、盈利或实盘资格证明；数据覆盖/价格响应/NaN/吞吐由 #409 并行处理。顺序与证书以 §4.4 为准。

### 强平边界一致性修复（2026-12-13）
ProductionLaw::committed_boundary 删除仅依赖逐仓/关闭 auto-add/触发清算而收紧现金下界的旧分支；保留原完整条件包络、迟到成交、费用、Funding 和资金需求。Binance 保险基金补偿有条件，不能据此无条件认证正财富。现有完整包络本身仍须在声明的模型价格/Mark、清算与费用支持上复核；没有充分支持则 Unknown。后续局部有证包络可收紧，不新增固定资金比例或强平概率门。本次源码最小修复尚未运行测试、未部署；#410/#408 保持开放。

### 二次源码审计（7254727d，未实测）
P0 数学。#410 仍需核对条件现金增长界、强平和迟到成交。P0 前进性：后台曝光 legal=恒 Ok，全部候选预播种；Switch 同 cursor 全量普通行，逐 H 重建处置；ordinary_moment_piece 全域财富 hull 与全局斜率网格可使实际富足候选 unavailable 或资源耗尽。candidate_coverage 为结构覆盖而非完整经济读数。#407 修复。#409 cgroup v1 缺失、活跃峰值、全 funded lattice 失效、Mark without_basis 与 Missing 回传；区分数据、预算、财富与实际负优势。已确认 Book 持久结构及 SHA OnceLock，不重复优化。未运行测试/部署，实盘资格保持 NotVerified。

### 2026-12-13 最小充分准入审计（基线 18293e00）
已确认 engine::quote_gate_for_model 对任意 authority_faults 全局拒绝、check_model_available 对任一 public gap 全局拒绝、healthy 对 halted 全局拒绝；其必要依赖/恢复语义须逐项验证，不能直接忽略真实故障。funded_inventory_lattice 对双方向共用最坏退出，FundedExposureBase::check 重复读取退出深度/资本项，是否重复计提须按实际资金桶证明。MarketSupport::of_limits 用订单价格过滤约束 Mark，和 #410 价格支持问题统一。现有 optimize_live_quotes 已接受排名未证的正优势，economic_valid_until 无统计 TTL，health::risk_usable 已按 book/private/account，不能重复实现。§6.1.1 冻结清退合同；本轮未改这些生产 gate 或运行测试，#407/#408/#409/#410/#411 仍待完成。

### Step 2 资本责任与准入（2026-12-13，未测试、未部署）
基线为 `claude/step1-progress` 6cf8eb33。本轮只编译（`cargo check --workspace --all-targets`），没有运行测试，没有部署；实盘状态为 NotVerified。
- **公共 gap**：只有 aggTrade 历史 gap 会让模型不可用，并让 epoch 退役（`has_model_input_gap`），因为只有成交事件会激发市场记忆。depth gap 只让当前市场降级，并按现状由 `has_current_depth_coverage` 拒绝。Mark 与 bookTicker 的 gap 只影响各自的消费者（`current_official_mark`、`current_book_ticker`），不再让模型退役。
- **ModelFault**：不再写入全局 halt `model_observation_unsupported`。`model_fault` 已由 `check_model_available` 拒绝全部经济决策，保护、减仓和 deadman 按各自的证据运行。同时删除了旧版 `public_ingress_overload` halt 的兼容清除，以及两个 runlog 死码。
- **PRICE_FILTER**：Funding 发布节点原来带有 `cash_by_state`，它用 PRICE_FILTER 上下限作为未来 Mark 的包络，而发布链实际按各状态自己的 Mark 结算 Funding（`physical_funding_successor`）。现已删除 `cash_by_state`、`inventory_funding_cash_per_long_lot`、`official_mark_support_money_per_lot`、`valuation_mark_ticks`、无消费者的 `ControlInputs::mark_domain_ticks`、`MarketSupport::mark_ticks_interval` 和 `check_mark_valuation_domain`。Funding 检查只核对官方下一结算节点；节点现金在快照校验时与签名证据逐项核对。
- **重复计提**：
  - 生成器中的逐仓部分减仓原来按 `max_price` 另扣一次费用准备。现在逐仓基差只扣该笔成交按自身价格已计入 `net_cash` 的 taker 费（`taker_reduction_with_fee`）。
  - 控制账户切面原来对 reduce-only 挂单按 `max_price` 预留费用，与可达库存退出负债中同一笔减仓的 taker 费重复，已删除该预留；其价格仍参与保证金价格。
- **按方向资金域**：`funded_inventory_lattice` 扩张某一方向时，只读取同向极值的退出负债，反向极值负债已定义时才参与取 max。反向盘口不可认证（Unknown）只影响反方向，不再否决本方向。
- **适用性**：`check_control_applicability` 不再因当前组合超出旧格点而撤下已安装的发布，仍检查 Funding 日历、账户格点和保证金。每个决策逐个检查基准与候选（`check_reachable`）。
- **矩与财富**：即时请求回报是物理现金，不再要求财富；财富资格只在 `ReleasedMoments::read_law` 中按分支判断一次。
- **发送复验**：同一切面（同时间、同序号）的决策不再重算 review 截止与选中计划。延迟切面与同时间但序号不同的切面统一按延迟规则绑定：执行签名不变，记录自身的经济/工作切面有效，并按当前状态重算。
- **STATE 224，SNAPSHOT 131**。

**逐仓强平现金边界（`committed_boundary`）证明及前提。** 记 q 为当前库存原子，P、S 为承诺势 `commitment_potential` 给出的最多买入/卖出原子，long = max(q,0)+P，short = S−min(q,0)。
- 首次退出前的任何执行，包括普通成交、taker 减仓和场所强平，都只能交易这些原子：买入总量 ≤ P+short，卖出总量 ≤ S+long。
- 每原子成交价 ≤ cap = max(top + sweep, ⌈Mark 包络上界⌉)。
- 每笔费用不超过 cap 处按原子向上取整的 maker 费（opening 部分），或 taker 费加清算费（reduced = |q|+opening 部分）。
- Funding 不超过 cap 名义（peak 原子）乘以已签名费率的绝对上界。
- 因此现金变化 C ∈ unit·[−(P+short), S+long] − X·q ± (fees + funding)，即代码中的 `change`；`support` 再与 0 取 hull。
- 资本 = 维持保证金（在跨越的 tier 上取 max）+ opening 名义 + fees + 名义 − support 下界；任何超出最后一个 tier 的情况返回 None（Unknown）。
- 前提（未证明，代码不据此收紧）：空头被强平时的回补价 ≤ cap。逐仓亏损由保险基金吸收属于有条件规则，不作为证书依据。前提不成立时，下界只在包络（不扩张参考策略、价格不跳出 top+sweep）内有效。

新增 `joint_fill` 测试，均未运行：
- 强平触发阈值，覆盖多/空、精确等于维持保证金、跨界 Unknown、无基差 Unknown；
- 部分减仓只扣一次自身 taker 费。

### Step 3 删除重复计算（2026-12-13，未测试、未部署）
基线为 `claude/step2-capital` 90e226ad。本轮只编译，没有运行测试，没有部署。
- **A7**：经核对，源码已是排序聚合（O(M log M)），并按后继精确累积 R/D/S。本轮只修正了设计文档中过时的"线性查找"描述，代码无改动。
- **边界证书**：`BoundaryMemo` 按状态缓存一次发布构建内的首次退出证书（`committed_boundary`），扩展优先级（`boundary_width`）、各候选 H 和各时间片共用一份。证书只依赖状态和构建内的常量输入；对更短的视界复用（覆盖区间包含检查）。Funding 费率从各 cursor 起的尾部和每次构建预算一次（`funding_rate_tail`，向外舍入），不再对每个状态遍历日历。SCC、势函数和拓扑原本已由 `JointRows::cash_graph` 共享（OnceLock），未改动。
- **冻结律**：`ConditionCache` 按 `law_identity` 缓存冻结模型派生的通道方向、命令相位律、BBO 位移律、Mark 更新律和价格包络（`FrozenLaws`）。每次决策的成交预测（`fill_forecasts_of_decision`）与发布共用，不再重建；发布路径复用 `from_model` 已算的身份指纹，不再计算两次。
- **退出前缀**：整本订单簿的退出前缀缓存到状态上（`exit_prefix_cache`），同一切面的账户切面、风险切面和资金格点共享，不再各自重扫。每个事件开始时以及自有挂单展示量变化时失效；按数量限定的前缀仍由各读者自建。
- **曝光点**：删除 `Exposure::points` 与 `ReleaseInputs::exposure`。它们是 baseline/candidates 分支的第二份拷贝；权重改为直接从已暂存的律加入（`Exposure::weighted`）。
- **诊断**：发布曝光枚举不再维护无消费者的逐价 `LevelTally`，它只供决策的 `LiveScanCoverage` 使用。
- **候选优先**：经核对已实现，包括基准优先、上次赢家/参考计划优先、根计划用 `check_live_plan` 做合法性过滤，以及按预留资源截止。逐批按需暂存的完整 A8 Anytime 未实现。
- **未做**：系统化排查全部无读者的公共字段；ReleaseStages 的 A0 诊断字段有日志消费者，保留。

## 每轮交接记录

在现有 issue/PR 记录 base→result SHA、实际部署身份、失败事实/时间窗/来源、首个阻塞与因果假设、相关公式/单位/生产消费者、最小改动、实际反例/测试结果、性能/资源/可估覆盖、真实预测及经济证据、删除项、PASS/FAIL/NotVerified、保留/回退/继续取证。历史由 Git 保留；本页仅维护最新状态。无实际证据不关闭未完成 issue；不要求所有 P1 研究完成才验证首单。

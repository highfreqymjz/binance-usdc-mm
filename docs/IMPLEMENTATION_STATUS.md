# 实施状态：目标与当前 main 的真实差距

本页部分真实运行记录依据 2026-11-15 分支 `feat/107-one-shadow` 与当时东京 Shadow 实测（见文末），**不是后来文档提交所证明的新 Rust 功能**；在这些证据中未连接真实账户、未发送任何订单。具体实现结论必须绑定对应实际代码 SHA、分支与目标机，不能把未合并 PR 当作 main。此处所有“已存在”仅指源码结构/入口存在；不能自动提升为可用、已校准、已实测、可盈利。唯一最终目标是 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)。

## 目前仍存在的代码及缺口

| 系统边界 | 代码已存在 | 相对最终设计尚未完成 |
|---|---|---|
| Cargo workspace | 只有 `mm-core`、`exchange-connectors` 两个 crate；`mm-sim` 已删除，必要的导出/校准迁入 `exchange-offline` | — |
| 公开 Binance | 协议/WS/REST、Snapshot/Delta、部分账户查询、Session、Canonical Book、WAL 和 Recorder | 所有能够通过 Binance 官方 API 获取的动态规则/费用/资金/订单/低频事实没有完成统一的来源/有效性/缺失处置准入 |
| Shadow 现状 | 唯一 `shadow` 模式 + 唯一 `mm-shadow-run`/`mm-shadow@`：无 Release 时只读采集，runlog 与退出报告写 `ModelUnavailable`；有 SHA 绑定 Release 时 no-send QVI 候选写 runlog；`real`为 Real 入口 | 完整联合 Release 缺真实校准及误差证据，所以目前只能以 `ModelUnavailable` 只读运行；60 秒滚动日志未做 |
| QR-Hawkes / Bayesian / QVI | 联合观察/后验/局部控制、显式联合参数假设、固定 T 价值、按动作 Readiness、结构化多层执行目录与库存/资金/风险代码已有接口 | 真实可识别的参数假设权重、动作条件执行-价格-财富核和完整继续价值仍须用实际自身订单证据校准；源码接口完成不等于目标 Linux 或 Real 实证验收 |
| 参数及模型发布 | `exchange-offline export-training / calibrate-release / build-release / verify-release`（不含发送入口）；构建、`verify-release`、Shadow/Real 安装共用 Core `ModelRelease::admit`：需要 `calibrate-release` 从自身留出拟合写入的真实数据分量资格（Hawkes 对 Poisson、延迟对先验、观测程序对模板等不劣于基线）、全部已知误差；风险 Release 另需联合假设、结构化动作、固定 T、历史观测律、逐动作真实执行资格以及受限/门控价值。Session 的旧结构硬门（隐藏状态数、HawkesMark/Queue 项）已删除。资格绑定 dataset/plan/report sha256，`verify-release --dataset --plan` 重算校准核对；缺少声明基线分数即 Unknown；任一风险动作缺自身订单资格的 Release 仅诊断，运行时不开新增风险 | 生成式构建（`release-plan` + `calibrate-release` 的 `generate`）可从真实公开证据生成整个多档程序：顺序执行目录、每档价格轴、共享扫单成交、指令进度、缺口/延迟成交观测律、固定 T 与远端界、计算出的误差项；物理转移出目录即报错（按构造闭合）。自身排队、延迟、成交后位移仍是声明先验，所以只能诊断。仍需从实际订单未成交生存/策略性删失、部分成交、CancelPending、通知延迟、成熟价格与净财富数据生成动作资格和匹配 continue value；公开 L2 无法提供未下单的自有 Fill/queue 标签；多档规模在目标机上的求解未验证 |
| Real 执行 | 真实 Binance 下单接口、账户/私有流、命令 FSM、WAL/fencing、watchdog 与部分恢复代码 | 实际账户手续费、限制、真实自有成交/取消竞态、Deadman、全面 Cancel All/条件订单、UNKNOWN、重启、独立保护与残余仓位退出未获端到端验收 |
| 延迟和日志 | 原始证据和运行日志/WAL、目标主机部署脚手架 | 全阶段 receive→proposal→send/ACK 计时、P99/P99.9、60 秒滚动 Debug、独立 Incident Bundle/自动误差归因未完成 |
| 部署 | 单 Shadow launcher/unit；`mm-install.sh` 只装 `exchange-connectors`、`exchange-offline` 与脚本；`mm-mkconfig.py` 可写入标明为运维假设的 Shadow 费率表 | 受权 Real、不可变版本包、独立 watchdog 安装升级闭环未完成 |
| 代码清理 | 已删除 `mm-sim`、`venue_double`、虚拟执行 E2E/kill 测试、合成 Release fixture 及其测试、数值 Oracle 测试、`core-kernel`/`core-model`、合成示例、`scripts/`、`deploy/tests/`、`tools/market-census`、`RUNTIME_BOUNDARIES.md`；回环/合成场景测试（bounded_recovery、stream loopback、reconnect budget、egress_halt、session_ingest、replay_acceptance、hot_path_performance、observed_kernel）；旧格式兼容（`BMMWAL01` WAL、checkpoint state-v1..v11、无 schema Release、旧 CTMC 包装、`observation_bridge` 与旧 `batch_signature`，取自 PR #105） | 保留：官方文档协议帧、真实录制帧、WAL/journal 恢复、费率合同、出站门控、safe_exit 等 Core 安全不变量；`examples/binance-service.json` 等合成配置仍被源码内单元检查引用 |

## 不得使用的验收替代品

- 不能用合成市场、Paper 账户、虚拟 ACK/Fill/订单、回测 PnL、独立 Oracle/Replay/Fault Harness 或刚好能通过测试的简化 Release 声称生产链完成。
- Mathematica 证明只能支持数学命题，不能证明 Rust/协议/状态机/真实账户已正确。必要生产 Core 的数值守恒、硬安全拒绝与 WAL 恢复仍必须在真实目标环境核验。
- Shadow 候选成交量、报价触达、假设 markout 不算账户实际交易、真实费用后盈利或容量。
- **Maker 费率必须由实际账户查询且为零**；不能用 Binance 宣传、fixtures、默认数值替代。其他动态 Binance 数据依 §2 获取。
- 用户未批准资金/风险/退出方案前，任何 GitHub issue、PR、Shadow 结果不允许真实下单。

## 同次完整交付的责任与未完成项（不是分阶段版本）

**一次性最终目标由 [#107](https://github.com/highfreqymjz/binance-usdc-mm/issues/107) 管理，所有活跃子 Issue 必须与最终 §16 同时通过验收，不允许先上线固定模型/高成交量/单手或虚拟策略作为替代。** 当前已存在的代码与服务器实验仅证明其实际覆盖的行为，不能按先前 P0–P5 递进把部分子系统称为已交付产品。

- [#91](https://github.com/highfreqymjz/binance-usdc-mm/issues/91)：确认旧模拟/第三 crate 清理及生产学习/恢复功能唯一 owner。
- [#108](https://github.com/highfreqymjz/binance-usdc-mm/issues/108) + [#55](https://github.com/highfreqymjz/binance-usdc-mm/issues/55)：真实 Binance 完整可得多档/账户/费用、因果观察和全量输入。
- [#96](https://github.com/highfreqymjz/binance-usdc-mm/issues/96)：Hawkes 保留、真实自身成交/未成交删失、联合 Z/Θ 后验、前瞻资格和匹配 continue value 原子更新。
- [#110](https://github.com/highfreqymjz/binance-usdc-mm/issues/110)：唯一净财富 Semi-Markov Bellman/QVI，完整多档/多量/层数/TTL/库存联合动作与 4096 模式爆炸修正。
- [#109](https://github.com/highfreqymjz/binance-usdc-mm/issues/109)：唯一真实 no-send Shadow 与 ModelUnavailable。
- [#54](https://github.com/highfreqymjz/binance-usdc-mm/issues/54) + [#111](https://github.com/highfreqymjz/binance-usdc-mm/issues/111)：真实执行/FSM/WAL/Watchdog/全面撤险，长期真实订单学习样本、60 秒 Debug 与事故/延迟。
- [#112](https://github.com/highfreqymjz/binance-usdc-mm/issues/112) + [#56](https://github.com/highfreqymjz/binance-usdc-mm/issues/56) + [#58](https://github.com/highfreqymjz/binance-usdc-mm/issues/58)：完整 Linux 发布与模型版本安全、数学/真实协议验收、实际净财富与学习资金账务。

## 2026-11-15 晚：准入、数值证书、恢复与发送门（#121–#125 及本 PR）

源码状态，不是目标机或真实账户证据；未部署、未访问账户、未下单。

- **统一准入（#121）**：构建、`verify-release`、Shadow/Real 安装只用 Core `ModelRelease::admit`。分量资格绑定原始证据清单、数据集、校准计划和拟合报告的 sha256；`verify-release --dataset --plan` 重算校准要求一致；Hawkes 需留出期时间重标检验（均值在 1 的两个标准误内）；声明基线却无基线分数即 Unknown。任一风险动作缺真实自身订单资格的 Release 只做诊断，运行时不开新增风险。
- **网格外动作（#122）**：非有限数值一律报错；Ŵ 不丢动作（越界即失败，需扩网格）；V/Û 只丢风险动作并计数，有排除即该候选价值 Unknown；Û 的动作集包含 Ŵ 的动作集。
- **会话残差账本（#123）**：内核状态记录本授权期已用的 Σρ⁺，每次复核只能用剩余的 D = B_V + B_W；重启、同一 T 下换模型不清零。
- **恢复（#124，待合并）**：Shadow 有保留统计快照时按已有的验证流程（身份、因果覆盖、历史重滤、原子激活）自行重新激活，失败即 ModelUnavailable 并冻结，不从先验重来；Real 仍须先干净核账。`ReplaceObservedModel` 的投影与历史重滤迁移在内核核验前一律拒绝。
- **同一模型时间（#125，待合并）**：Core、在线、重滤、导出、评分共用 `evidence_step`：有事件标签的同时刻观测做零时间条件更新，无事件的零长度区间跳过，不再因同时刻观测判模型故障。
- **发送三条通道（本 PR）**：`admits_send` 取代 `can_trade`：新增风险需五项全部就绪；不发命令的等待必须让现有活动/在途/未知订单的可达敞口仍在硬风险合同内，否则判 ProtectiveActionRequired；撤单/减仓只要求整组计划的合法执行前缀和已核对仓位。

## 2026-11-15 最终数学定稿与 PR 分支边界

- [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md) 已明确用户授权的**绝对终点 T、清算 g、Post-only/Maker 被动经营边界、方向/持仓时限与风险余额 r**。这些是数学与目标要求，**不是**本仓库已经在目标服务器实现或验收的事实。
- 同一固定模型语义 `M` 下收到真实市场/自身订单、部分成交或未成交，后验 `b(Z,Θ)` 正常移动并直接评价适用域内 `V^M(t,X,b,r)`；只有模型/后验表示/支持域、授权 T/g、风险合同等变化才需要新继续价值资格与未决订单信念迁移。这与现有点估计静态 Release 的部分实现可能不同，仍是待完成接口。
- 本轮修订前 main 为 `60234d1`；本轮的 GitHub main **文档提交**不会证明 Rust `Clock.decision_time` 的滚动时钟与固定 T 一致、真实学习闭环已实现、模型更新已安全接入或 Real 已获真实资金资格。上述项目目前均为 `NotVerified`。
- [草稿 PR #115](https://github.com/highfreqymjz/binance-usdc-mm/pull/115) 截至本次核查为 **Draft／Open／未合并**。PR 描述的结构硬门删除与部分真实留出评分仅属于该分支及指定分量；不能在 main 状态表中按已合并计，也不能由单一市场/延迟分量资格推导自身多档 Fill/条件价格/完整资金与动作域资格。
- 分别验收市场统计资格、实际自有订单/主动取消条件删失/条件 markout 的真实动作覆盖、可清算财富及方向风险、候选内部值差误差和候选外未知 scope gap。无新增单须区分 `EconomicWait / ModelUnavailable / OutOfDomain / AuthorizationDenied / ProtectiveActionRequired`，不能统一解释为没有盈利机会。

## 2026-11-16 A1–D2 数学审查（基准 main `00cde14`）的落实状态

- **A1 已改**：共同因子在网格节点处只取所有加载坐标同时落在网格层上的公共步长（宽模板），不再对斜向落点插值；没有公共层时拒绝该网格。Builder 让两侧价格轴共用同一间距。这样在节点处局部一致；全局收敛还需比较原理、CFL 和无零成本干预循环，仍为 `NotVerified`。
- **A2**：`MultiEventStep` 只证明数值 Markov 链相对其精确矩阵指数的误差，不覆盖网格、截断或模型误差（报告已写明）。
- **A3 已改**：`rate_bounds` 只要任一节点在两张切片中不受支持就不给界；远期限决策随之为 `DecisionUnidentified`，不新增风险。
- **A4 已改**：在线准入只由插值模板节点（各准入时间层）的余量检验决定，去掉 x 点单点检验，使 Û 依赖的动作在线必然可用。不声称单元内 inf m > B。价值结论仍是 U(S₀) − J^π(S₀) ≤ B_U + D。
- **B1 已改**：`SideState::Order::gap_ticks` 和 `Catalog::gaps` 让同侧每张后续挂单的间距成为执行状态，候选是允许集合上的任意间距向量。成交价按累计偏移计算；前缀离场后价格轴按新首单的偏移重定基；引擎阶梯检查接受集合内的任意间距。中间撤单和改价仍不在动作集中，`action_restriction` 仍为 Unknown。
- **B2 已改**：可以有多笔公共成交同时等待；自身成交按 Binance 成交 ID 落在 aggTrade 的 [f, l] 区间内精确配对；排在它前面的等待成交按私有流按时间顺序送达判为无自身成交。配不唯一、一条通知成交多笔、私有批次排在被配对成交之前，都明确报模型故障。等待期间不做经济决策，保护性退出不受影响。等待造成的价值损失没有认证（`NotVerified`）。
- **B3 已改**：隐藏状态为 (θ, 买侧在途命令已生效, 卖侧在途命令已生效)，以速率 1/a 作为隐藏转移生效；扫单只在已生效状态下成交；未成交的观察按贝叶斯更新后验。
- **B4**：在声明的数量分布下归一性成立，代码无需改动。
- **B5 已加检查**：报告写入 Feller 条件 κ(1±θ) ≥ σ² 是否成立；不声称估计一致。
- **C1 已加证书值**：报告写入积分核谱半径上界；不声称与不平衡协变量的联合平稳。
- **D1 已改**：Core 在每个事件后，按"盯市亏损 + 持仓平仓准备金"首次穿越最大亏损时，锁存 `liquidation_loss_limit`（Reduce 退出档）。
- **D2 已改**：新增风险前，用实时盘口（去掉自身挂单）验证最坏可达库存能在 `exit_ticks` 内平掉（`ActionSupportManifest::exit_ticks`），否则 OutOfDomain。该退出律能否一直保持到 T 仍未证明。
- **A1 全局收敛**：代码已检查转移速率非负、插值权重非负、CFL 细分和同时刻干预循环；极限 QVI 的比较原理是数学证明项，`NotVerified`。

## 2026-11-15 Readiness／恢复合同补充与实现缺口

最终设计 §9.7–9.9 已补充用户确认的按动作 Readiness、未知历史价值误差、联合参数/β记忆一致性、版本兼容统计状态恢复及同模型内无需重发 Release。绝对 T/g、真实资金授权和所有安全边界不变。

本分支已删除 `session::warm`、`ModelRecovery.warmup_ns/maximum_rewarms` 和 `Artifact::rewarm` 的先验重置入口。缺口、物理时间断裂及不相容恢复不靠等待解除；保护性取消/核账不受统计等待门约束。每个候选记录 Observation/Belief/Value/Action/Authorized 证书及 `EconomicWait / ModelUnavailable / OutOfDomain / AuthorizationDenied / ProtectiveActionRequired` 分类；风险动作缺任一项即不提交，但不误记为 ModelFault。

清理审计基准 main@e6a6795：两 crate 源目录共59,363物理行（含内嵌单测/注释/空行），独立Rust测试5,473行，Rust共64,836行；受Git跟踪的文本70,339行，不含二进制/构建产物/Git历史。对比 aac3794 文本111,542行，净减41,203行。`mm-sim`、venue_double、重复Shadow、旧Replay/Oracle/CI已移除；#91包含的固定特征/结构硬门/模式上限和真实学习/恢复/发布闭环仍未闭合，不能以代码量下降判完成。

## 证据声明

开发分支 `fix/54-statistical-restart-20261115` 已实现重启前的非激活统计快照：保存模型/制品身份、后验坐标（含模型内记忆）、模型时间、Core 来源水位、似然和风险余额；重启后仍清空活动后验/旧 Proposal/私有健康，Attempted 仍变为 UNKNOWN，仍需核账。保留的 Core 来源水位不自动证明模型已消费每条消息，更不证明停机期间没有事件。Session 与 Core 的旧先验重置入口不能绕过此待验证恢复。退出报告如实显示 ModelUnavailable。

本分支整合统计快照，并区分 Core 已提交水位与最后成功条件更新的 `continuous_sources`。两套水位与原模型制品身份一起保留；β、mark scale、事件通道由 `MemoryBasis`、逐参数假设证据 hash 和完整模型指纹约束。缺口识别及迟到历史成交具有独立发布观测律；在支持范围内按 journal 的本机可用顺序完整重滤并核对当前执行签名、风险余额和水位后重新激活，不支持则继续冻结且不重置先验。模型换版必须原子绑定旧制品、旧后验、已消费水位及明确的历史重滤/认证投影证据。State schema 为15、Release schema 为3，固定 checkpoint 相应更新，旧版本不静默解码。未部署、未访问账户或执行订单。

## 真实数据与模型身份底座：本分支边界

基于 `main@7356b56`（已含 #116/#117 的 MemoryBasis 与非激活统计快照）。#115 未合并，自动构建/安装脚本未运行；这不是完整系统的 Linux Shadow 验收，也不关闭 #108/#55/#96。

| 边界 | 已实现 | 支持范围及未知 |
|---|---|---|
| 公开来源 | depth、aggTrade、bookTicker、mark 分源；epoch、原生 ID/parent/U、E/T 语义、receive、连接、raw/规范化 hash 入 Core | 完整 L2 仍是聚合深度，不识别自身队列或撮合生效时间 |
| 时钟 | 取单调 receive 时采真实 wall；未记录则 Unknown（Frame 的 0）；mark T 仅作 nextFunding；server time 保存 offset 区间 | 不由时间戳推出 20ms 生效延迟；Unknown 不填 receive |
| 规则 | 生产公共 worker 经原 broker 查询 exchangeInfo/time，原始响应进 evidence WAL；Session 验规则后统一 Frame 入 Core；账户恢复的规则读取和周期 clock 也保留身份 | 未提供未来有效期则 None，不声称永久有效；实际账户/手续费仍受原权限与核账合同约束 |
| 幂等与补收 | 每源持久化至多256个原生 ID/hash；重复不重复学习；冲突锁模型；近期遗漏 aggTrade 记为历史引用，不改当前 trade 或过去策略 | 窗口外旧事件无法识别时明确拒绝，要求重建；不声称任意长历史已恢复 |
| 盘口重建 | 快照先验证 U≤snapshot≤u，再验证 pu；重复旧深度可重建新快照，但不重复计入模型；重建前不报价，沿用协议 deadline | 修复当前盘口不等于补齐 Hawkes 历史，history_incomplete 不靠新数据或等待消失 |
| 提交/过滤 | Core 已提交后不回滚解析/成交去重游标；成功过滤才移动模型水位；缺口不当作无消息生存；补收后仅在 Release 明确支持缺口/历史成交观测律时重滤；每次候选记录后验/水位/价值/动作/授权证书 | 真实参数权重与自身订单资格仍须由实际数据生成，源码资格合同不能替代运行证据 |

Funding 预测精确保存 atoms/scale、E 与下次结算时间，不写现金、不产生自身 Fill。来源元数据、规则/clock 响应、重复/历史引用及重复深度重建不冒充额外随机市场事件。启动只报告 `ModelConfigured`，不提前报告 `ModelReady`。

定向核查覆盖官方协议 fixture、重复/冲突、近期补收、重启/checkpoint、深度重建不重复学习、Funding 非现金、协议等待截止和源缺口，并保留 Core safe_exit、WAL/journal 与 Hawkes MemoryBasis 核查。目标 Linux 全链路运行/尾延迟、真实账户资格为 **NotVerified**；按用户要求，完整系统统一验收前不部署。

目前**没有证明完整 ModelRelease 已经用真实联合市场/自有执行样本校准、Shadow 连续运行达到目标尾延迟、Real 能在所有故障下核验清除残单、净收益经过真实账户验证**。真正的运行结果必须附代码 SHA、模型身份、目标服务器和账户允许范围，按实际证据更新本页，不能用文档提交代替。

## 目标服务器实测（2026-11-15，东京 Lightsail，2 核 / 1.9 GB）

- 安装：`mm-install.sh --no-build`；`mm-preflight.sh` 全部 PASS（chrony 偏移 2 µs；wal-bench 19 034 records/s，commit p99 10.4 ms）。
- 实例 `binance-SOLUSDC`：配置由真实 `exchangeInfo`（sha256 `8707139a…`）生成；`mm-shadow@binance-SOLUSDC` 运行 `shadow`，无 Release，runlog `gate_blocked_model_unavailable`，退出报告 `"model":"ModelUnavailable: no ModelRelease configured"`、`failures: 0`、`clean_shutdown: true`。
- 发现并修复：公开流每 45–55 s 误判"book snapshot timeout"断线重连（Binance 快照走 REST，`book_ready` 却只认旧 Kraken 格式的 WS 帧）。修复后 5 分钟内单连接、无重连。启动时偶发一次 `snapshot bridge missing`（REST 快照落后于 WS 流），重连后恢复。
- 恢复修复：带 `RepairTorn` 的 resume 原先在只读身份检查处就被撕裂尾记录拒绝，永远走不到修复（main 上 `daemon_wal` 已失败）；`Engine::inspect_state` 改为按配置的尾策略只读到最后完整记录。
- 本机内核处理延迟（runlog `latency_session_apply`，10 s 窗口）：p50 0.13 ms、p99 4.2 ms；这不是 Receive→Proposal 全链路，没有模型时也没有 Proposal。
- 存储：约 10 GB/天；配置上限约 36 GB（archive 32 GiB + 在位 WAL 2+2 GiB + runlog 256 MiB）。

# 运行手册：当前入口、发布与验收

## 0. 当前运行验收门禁（2026-11-18 UTC；main 4c17feb 审查快照）

执行前先读 [Certified QVI 完整实施路线](CERTIFIED_QVI_IMPLEMENTATION_ROADMAP.md) 以及 [实施状态最新段](IMPLEMENTATION_STATUS.md)；旧日期的机器数据不等于新 SHA 的运行证据。当前普通新增风险资格仍 Blocked，**操作员不得据本页直接启用 Real 普通 Maker**。

- 冻结源码 SHA、目标 Linux ELF/manifest、Release/Model/K/Value/T/g、Raw→Canonical source、真实账户规则/fee/request 间隔及硬无发送 Shadow 配置；在独立目录部署，绝不直接拿旧 State/WAL schema 当已迁移。
- Shadow 必须真正使用完整市场/联合后验/QVI/错误资格路径，保留 Shadow 无发送硬约束；没有 Release 的只读 Recorder 数据不能填完整 Receive→Proposal。
- 每次运行记录真实 Binance 源覆盖/有效期、Hawkes/过滤数、QVI 决策数/秒、Proposal 数、真实 Send/Fill 数（在 Shadow 应为零）、ComputeDeadline、根部 g 处置求解次数、P99.9/RSS/backlog、Unknown 分类和保护状态。目标 300Hz 是轻量决策研究目标；不得用 300 次发送代替该指标。
- 当启用/改变服务器时间或请求额度相关代码，至少核实 source-clock uncertainty 与 driver/RequestBudget 使用一致的保守窗口，所有 Safety 预算/权限和实时重核仍有效；未知只使增加风险失败，不使保护性核账/撤单被禁止。
- 所有普通 Real 必须先具备数值/统计/同策略路径风险/完整 g/真实账户许可和独立用户授权；普通新风险诊断 gate 不得修改为硬编码放行。未执行/无目标机时明确 `NotVerified`；不启动 CI/模拟 PnL/未获准真实发送。


原运行命令部分记录于 2026-11-16；本页上方 §0 是 2026-11-18 的审查门禁。唯一规范为 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)，当前能力及缺口见 [IMPLEMENTATION_STATUS.md](IMPLEMENTATION_STATUS.md)，数学边界见 [MATHEMATICAL_ACCEPTANCE.md](MATHEMATICAL_ACCEPTANCE.md)。运行模式只有 Shadow Run 与 Real Run；Recorder、Query、Stop、Warmup、离线发布和 Watchdog 是辅助职责。

**当前状态：普通新增风险模型尚未取得完整准入，最新目标机部署未验证。** 2026-11-16 的目标机快照曾无 ModelRelease 并报告入站过载，见 [历史目标机审计](evidence/2026-11-16-target-audit.md)；**不能**据此推断 2026-11-18 的服务器仍在运行同一版本。PR #191 作者报告在东京运行新的 Shadow、定位到 `maximum_branches=64` 容量超限，但没有最新整链路 P99.9/RSS 的闭合报告。以下命令是操作合同，不表示本轮已执行。历史 2026-11-15 无模型 Shadow 不覆盖当前实现。

## 1. 只读入口与 Shadow

~~~sh
cargo build --locked --release -p exchange-connectors
BIN=target/release/exchange-connectors

$BIN --venue binance --environment live --symbol BTCUSDC query instruments --state-dir /tmp/mm-public
$BIN --venue binance --environment live --symbol BTCUSDC capture --seconds 5 --output /tmp/mm-public.ndjson --state-dir /tmp/mm-public
$BIN --venue binance --environment live --symbol BTCUSDC shadow --config /absolute/config.json
~~~

BTCUSDC 仅示例；实际地区、账户和产品权限分别确认，451/403 不绕过。capture 只保存原始公开证据，不赋予规则/账户/模型资格。完整 Shadow 通过 canonical 请求账获取真实规则、时间、市场来源和运行状态。

Shadow 必须配置 runlog，拒绝 private/execution/control socket 和发送能力。没有 model_release_file 时只做真实公开采集，报告 ModelUnavailable，没有 Proposal；不会自动启用简化报价策略。有文件与 SHA 也必须通过 ModelRelease::admit，不能用“诊断”绕过风险模型准入。公共样本和 Shadow 候选不是自身 Fill 或动作因果训练证据。

生成配置使用 deploy/bin/mm-mkconfig.py，并显式给出规则刷新周期/最大接受年龄、传输排空与服务器时间不确定度、请求范围独占合同。真实 rateLimits 重建每个窗口/维度/成本；模板数值不是实际保证。共享 IP/账户范围未隔离时不能声明独占。参数与完整调用见 [deploy/README.md](../deploy/README.md)。

## 2. 权威事实、未知与配置

- 规则、Tick/Step、交易能力、请求限额、服务器时钟和公开行情来自真实官方 WS/REST；保留 source/epoch/实际接收时刻/原始证据/有效期。规则有效期是运维接受策略，不是交易所永久承诺。
- 获授权账户从 commissionRate、Account/Symbol config、仓位/逐仓保证金/档位、全部适用订单、User Trades、Income/Funding 和私有流取得事实。运行中配置变化、缺口、未知或过期均使受影响新风险失效。
- Real 首单前实际 Maker 费率必须为零，单向/单资产/ISOLATED/isAutoAddMargin=false、保证金币种、资金和全部权限均核验。公开数据不能给出账户佣金或真实队列位置。
- 凭据只通过受控环境文件/凭据引用，不写代码、Git、日志或 Incident。没有提现/转账权限。examples/binance-shadow.json 仅说明配置结构，不能改开关成为资金委托。

## 3. 因果观察、学习与固定 M

Session 已移除 Held/Frozen 等经济等待队列。public/private/side/no-message/reconciliation 观察立即以 Event::EvidenceApplied 进入 Core，同事务保存真实 canonical 事实与 JointPosterior。隐藏物理成交先改变分支财富/库存，通知随后条件化；真实 Ledger 按实际 Fill 身份记一次。未知交付期限和空历史页面不能标 no-fill。

固定 M 中，真实观察只移动同一 b(Z,Θ)、账户和 r，由 rooted window 在线求解根决策；不逐笔重新求解整个 T。官方 Mark 的连续财富采用分支物理库存和实际合同单位。当前有限 continuation/有限 cubature 不覆盖任意连续实时状态；域外与计算超限分别报告 OutOfDomain/ComputeDeadline。

长期自身学习从持久 Core 事件派生冻结决策预测、真实命令/订单生命周期、成交/费用和成熟 Mark。独立 LearningStore 保留索引/游标/段完整性，与恢复 WAL 和60秒 Debug 分开；存储失败锁存并阻断相关新风险，不能丢标签后重新起 prior。具体容量来自当前运行配置与实现，不能依赖本文件旧常量。没有真实自身订单则没有这些执行样本。

`learning-report --config config.json --dir learning/` 使用配置中的 `core_wal`，要求从 Initialize 开始完整保留、当前格式的真实 Core 历史。报告先调用原 Core 状态转移重算，再逐项核对长期记录、预测分数和后验及归档截止的 WAL 链。正常轮转段会读取，缺段、旧格式、内容变更或错账户/单位均拒绝；检查点不能替代缺失的中间证据。归档截止之后追加的 WAL 不影响该截止核验。没有已评分预测时，`joint_prediction_recomputation_verified=false`；核验记录不授予统计或经济资格。

## 4. 离线构建与资格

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
exchange-offline verify-release --diagnostic-only --input diagnostic-release.json --dataset dataset.json --plan plan.json
~~~

`--diagnostic-only` 只跳过发布时的生产经济资格断言，**不会**跳过 Joint 结构、来源、支持域、数值构建条件、模型身份或完整重建；输出的 `production_admitted=false` 不能用作资金许可。Shadow 由 `run_shadow` 硬拒绝私有数据、执行及控制 socket 后才允许加载结构有效的诊断 Release；Real 的 Session 仍强制 `ModelRelease::admit()`。诊断过程中碰到 `OutsideSupport`、错误上界 Unknown 或传播失败，应记录真实反例而不是退回 Dense、使用固定报价或者在 Real 放松门禁。

`--core-wal` 从真实 Core WAL 的最终状态生成 `joint.seed`/`seed_catalog`（与在线条件化和训练导出相同的观测特征；有活动订单或未决命令时拒绝，须重过滤）；`--execution-latency-seconds` 是实测部署延迟，写入计划的 Hawkes 方案。`joint.physical_hawkes` 为 null 时，`calibrate-release` 以交易所事件时钟（成交 T、深度 E）拟合物理时间 Hawkes 并绑定通知律的校准身份；单相位公开交付率由实测“接收−交易所时间”得出，私有交付保持 Θ 先验。生成器的 `minimum_review_seconds`（不小于实测的接收到决策回路时间）给出在线可选复核计划 δ = maximum_review_seconds/2^k 的下限，由 Bellman 最大化在其中选。订单数量由资本归一化：mandate 给 `sizing: {capital_product_atoms, protected_product_atoms}` 并留空 `order_lots`，`release-plan --core-wal` 在记录的官方 mark 下推出候选数量：q_min 为交易所最小合法量，q_max = min(交易所最大量, 最大持仓, C_base/初始保证金率可支撑的名义额)，候选为 q_min·2^k ≤ q_max，每个候选的 ρ = 名义额/C_base 记入计划。QVI 在这些候选中选，固定比例不被采用；候选只是优先生成器，其余整数手数未评估，不声称数量最优；q_min > q_max 时报 NoFeasibleOrder。统计资格的前瞻检验用 `exchange-offline compare-prequential --model 发布谱系学习日志 --baseline 基线谱系学习日志 --split-ns 留出起点 --alpha α`：两份日志须对同一批真实观测打分（基线谱系用 `replace_model_refiltered` 在同一段证据上重过滤）。按 Core 序列对齐 `prediction_scored` 记录，报告留出期累计对数似然比的运行最大值是否达到名义阈值 ln(1/α)。日志本身尚未验证 Ville 检验所需假设，因此不会据此拒绝基线。公开行情分数不给任何自身订单分量授予资格。T 后处置 g 用 `joint.generated_exit`（`dispose_seconds`、容量、`tail`）在生成的目录上自动产生：有在途命令时等回报，有报价单时并发全部撤单，之后用已识别的 reduceOnly IOC 平仓；`joint.exit` 与 `generated_exit` 只能给一个，手写模式编号的 `exit` 仅用于审计复现。输入必须符合当前严格 Rust schema；这里的 mandate 是评估/生成合同，不自动成为 Real 资金授权。Generator.joint 要有真实 causal posterior seed、独立的 physical_hawkes、通知 law、传播/容量合同、显式 exit/reduce。公开 receive-time Hawkes 拟合不能替代物理时间模型识别。公开队列/延迟先验不可冒充真实自身订单证据。

训练导出使用 dataset v3：保留逐包 source/epoch/receive/apply/交易所时间语义、覆盖游标、本次真实观测字段，以及有容量限制的原始 JSON 内容表。CanonicalOnly 明确原始字面编码不可得；不能补写默认精度。每段初始 canonical 快照与真实来源时间独立于模型 `prior_time` 和首包新观测。需要模型先验的评分要求初值时刻与序列开始一致，不能把旧 seed 随分段平移。市场拟合只消费实际收到的字段；Mark/BBO 差值是各自最近收到值构成的异步信息坐标，其拟合不证明同步物理价格或连续观测密度已识别。

可配置 order_lots、独立订单价格与层级支持等并不证明全合法动作覆盖；节点/容量不足不得缩成一手或删正概率 outcome。joint.reduce 仅在所声明 scope 下生成受限 IOC 减险 law；参数 provenance 不构成未来经济资格。旧 exit_ticks/failed_exit_probability/failed_exit_ticks 的诊断字段不构成 Joint 的终端 g。

ActionEvidenceSummary 是诊断证据引用，不能授予新风险。真实留出评分、模型 SHA 或 build/verify 成功不能替代连续域、完整 action-conditioned 未来 law、路径风险和退出价值界。当前生成程序明确保留相关 Unknown，不能手工填零或放宽 ModelRelease::admit。

## 5. 绝对 T/g 与资金委托

RiskMandate.expires_ns 是绝对经营终点 T；数值 window/review 不会重新授予时间。普通 Maker 风险只允许在授权内；T 后按固定 g 撤单、核账和处置，资金/费用确认可晚于 T。

JointExitContract 在同 K 下选择固定可观察 g。dispose_until=Tg 是有限处置图边界；tail:null 要求边界 resolved，否则拒绝。tail 存在时只有经过精确闭包/吸收/区间残差重算的有限平稳子域可接无限续值，不把正 survival 删除。当前子域不支持一般多分支/pending/连续状态退出；数学边界见验收 §9。

资金委托必须明确账户、市场、准许动作、quote_sides、max_absolute_quantity_atoms、max_gross_quantity_atoms、max_holding_ns、max_exposure_atom_ns、最大可接受损失、资本与原 T/g。exit_policy 必须等于 Artifact::approved_exit_policy_identity 的实际政策身份，绑定 g 的经济语义；求解容量和容差不改变该身份。设置一个非空任意字符串不再足够。

路径敞口/持仓时钟和本机已观察的损失、margin crossing 锁存进入 State/WAL，不因重启或发布重置。它们是实际保护，不证明模型已覆盖未通知物理路径、强平/ADL 和连续首次穿越。

## 6. 重启、重过滤与模型替换

- 重启保留 retained posterior、θ/Hawkes 记忆、交付/去重水位、模型/价值/风险身份、真实账务及已用资源；发送权限、私有健康、旧 Proposal 和 dead-man 租约不自动恢复。
- ReactivateContinuous 已有显式校验入口，不再是“永远没有恢复入口”。恢复需要完整因果证据和当前 known projection/订单/资源/时间/模型相容，不能将停机当无消息或将晚到证据回填过去。
- ReplaceObservedModel 从保留因果历史以新模型亲自重滤，再验证当前状态及原 T/g 后原子替换。待发普通风险命令必须先按原决策完成或撤回；现有订单/UNKNOWN、已用资源及观察身份必须迁移相容。无法相容则拒绝，保护职责继续。
- 不能改 checkpoint/release 的版本号、删 WAL、清 prior 或等待固定 warmup 来获得资格。旧 schema 原始证据保留；完整历史重过滤或严格有界迁移有依据后才处理升级。

源码审查基线 4c17feb 中，`engine.rs::STATE_VERSION=27`、Joint law schema 检查为 4、builder 标识为 v13；其余 Release/Action Evidence schema 必须在部署前从同一版本的源码及不可变 Release 核对，不能仅依靠历史 Markdown 数字，同版本 fixture 由当前 State 真实编码/解码及摘要核验；最终操作前须确认二进制/fixture/制品版本一致。旧 rolling clock、held queue、缺 required nullable 字段的合同明确拒绝。Program/Artifact、训练数据和拟合配置必须声明同一固定 `time_origin_ns`；所有 T/g 数值坐标相对该原点，授权截止仍用绝对整数纳秒。禁止以每次重启重设原点或减去已经浮点化的 epoch 秒。Frame.wall_time_ns=0 仍代表没有墙钟证据，不用于交易所→本机延迟统计。

模型故障、源缺口、未知历史、OutOfDomain、ComputeDeadline、AuthorizationDenied、EconomicWait 和 ProtectiveActionRequired 分别记录；不能把零新单统称无机会。更换文件、配置或重连不会自动清除 ModelFault。

## 7. 不可变 Linux 发布

只有完成最终源码提交并在匹配目标架构/ABI 的 Linux 构建机上使用精确已安装工具链，才产生生产 release：

~~~sh
deploy/bin/mm-release-build.sh --out /absolute/build-output --toolchain VERSION --model-release /absolute/model-release.json
deploy/bin/mm-release-install.sh --release /absolute/upload/RELEASE_SHA
deploy/bin/mm-release-install.sh --release /absolute/upload/RELEASE_SHA --switch
# 回滚选择此前经过重新核验的不可变版本：
deploy/bin/mm-release-install.sh --rollback PREVIOUS_SHA
~~~

VERSION 必须是精确 Rust 三段版本，RELEASE_SHA 是 manifest SHA256 目录名。脚本拒绝脏源码/未跟踪构建输入，绑定 source/Cargo.lock/compiler/target/bin/model 身份。安装核对完整文件集合、哈希、模式、无链接/特殊文件、ELF 架构和可选模型身份，锁内拷贝后再次核验/fsync/原子发布。既有版本也重新核验，不覆盖。

切换/回滚必须停服务并完成必要撤单核账；脚本不自动启停服务。回滚二进制不回滚账户、真实成交、WAL、风险资源或资金授权。ELF 架构相同不代表 ABI 或实际系统调用已验收。mm-install.sh 的开发 manifest 明确 non-production，不能启动生产 Real/watchdog。

## 8. Real 与独立保护

**本次没有 Real 授权；完整生产准入尚未闭合。** 源码入口已具备以下检查，真实效果仍须获授权账户和目标机实测：

1. Real 与 watchdog 使用同一不可变 Linux release 的 launcher/binary，完整验证 manifest。Real 要 private=true、execution、owner-only control socket、runlog、SHA 绑定 model_release_file，禁止 inline release。
2. /etc/mm/INSTANCE.authorization.json 使用 mm-real-authorization-v1，包含 approved_by/approved_at/expires_at/config_sha256/binary_sha256/scope；scope 与实际账户、venue/environment/symbol/exit_policy 一致。文件必须 owner-controlled、非链接、无组/其他写权限，读取有界并验证读取期间未变化。不能自动生成签字身份或扩大已授权范围。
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

最终人工验收记录实际 code/model/config/risk/schema SHA、主机/内核/CPU、时间、真实命令与结果、完整阶段 P50/P95/P99/P99.9、peak RSS、WAL/恢复/UNKNOWN 和保护证据。只执行设计 §14.3 所需确定性 Core/账务/协议不变量；不新增 CI、模拟交易所、策略 Backtest 或数值 Oracle。最新测试回报见 IMPLEMENTATION_STATUS；有限输入通过不能代替统计或真实经济结果。

剩余部署阻塞必须如实记录：目标机当前没有构建工具链，旧 public Shadow 入站过载且无 ModelRelease；完整连续/统计/路径/一般 g 模型仍未知；真实账户未授权。解除其中一项不自动解除其他项。

### 唯一的在线联合控制路径

在线只有一条受支持的入口：以实时联合后验为根的 Rooted Sparse Window（`joint.rooted_window`，发布时必须存在）。Alpha continuation、Dense 网格值及其门控已从代码中删除，不再作为发布或运行模式存在。带 `continuation` 或 `value` 字段的旧 release JSON、带 `ContinuousEvidence` 记录的旧 Core WAL 不再能解析，需按当前 schema 重新生成 release、重新建立会话；有未结清的真实订单或 UNKNOWN 命令时不得这样做，必须先完成核账。
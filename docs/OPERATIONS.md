# 运行手册：当前可执行入口与最终生产要求

**目标规范**：[FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md) §2、§7、§9、§12–19；**多 Agent 文件所有权**：[AGENT_IMPLEMENTATION_PLAN.md](AGENT_IMPLEMENTATION_PLAN.md)。**代码状态**：[IMPLEMENTATION_STATUS.md](IMPLEMENTATION_STATUS.md)。唯一目标产品为 Binance USDⓈ-M 独立单交易对实例；正常新增风险限合法 Post-only/Maker，被动经营至用户声明的绝对期限 T，到期按 g 撤单/核账/库存处置；所有能力一次性交付，产品运行模式只有 **Shadow Run** 与 **Real Run**。Recorder、Capture、Query、Stop、Watchdog、预热和显式发布是辅助职责，不另成策略模式。

## 当前真实只读命令（不是正式 Real）

```sh
cargo build --locked --release -p exchange-connectors
BIN=target/release/exchange-connectors

$BIN --venue binance --environment live --symbol BTCUSDC query instruments --state-dir /tmp/mm-public
$BIN --venue binance --environment live --symbol BTCUSDC capture --seconds 5 --output /tmp/mm-public.ndjson --state-dir /tmp/mm-public
$BIN --venue binance --environment live --symbol BTCUSDC shadow --config <mm-mkconfig 生成的 config.json>
```

以上 `BTCUSDC` 仅是语法示例，产品/账户权限/可访问地区须另行确认。`shadow` 是唯一 Shadow 入口：没有 `model_release_file` 时只读采集真实公开事实，runlog 与退出报告（`model` 字段）写 `ModelUnavailable`，不产生候选也不启用简化策略；有 SHA256 绑定的合格 Release 时记录 no-send QVI 候选。`shadow` 必须配置 runlog，并拒绝 private、execution 与 control socket。`real`是 Real 服务入口，需要单独授权。

## API 权威数据与配置

- 启动从 Binance 真实 `exchangeInfo`、Server Time 等获取产品/合约状态、Tick、Step、交易能力和请求限额；公开 WS/REST 使用 Depth Snapshot + Delta、BBO、aggTrade、mark/index/reference、Funding及必要的实际源。严格依数据有效期和缺口合同处理。
- **获授权账户**分别从实际 API 查询 `commissionRate`、账户/逐仓/持仓、保证金/杠杆档位、真实全部活动订单（含适用条件/Algo）、User Trades、Income/Funding、私有事件/当前限额。不能用示例费用、初始化现金或旧规则假装当前账户事实。
- Real 首单之前，实际 Maker 费率必须严格为零，产品/账户/地区资格、模型 Release、风险委托、可达库存、WAL/fencing、可用保护预算、独立 watchdog 和已生效的交易所 dead-man 都须核验；关键事实未知或过期禁止新风险。
- `examples/` JSON 是**当前接口的合成工程夹具**，不能改一个 `trade=true` 或执行开关当作真实交易配置。交易所事实由 Connector 动态查询，风险委托（含 T/g、方向敞口、持仓时限及识别预算）来自用户明确授权；固定 M 内真实订单持续更新后验 b 而无需逐笔重发 Release；模型语义/支持域变更时发布相容价值并迁移未决订单后验；**当前代码**仍可能只接受旧式冻结 Release，不能以该现状覆盖最终设计。
- 凭据只通过有严格文件权限的 `BINANCE_API_KEY`/`BINANCE_API_SECRET` 或明确允许的凭据引用；不写入代码、Git、日志/incident，也不得赋予提现或转账权限。受限地区/451/403 直接锁定，不切 host 绕过。

## Shadow 预热、真实订单反馈与受控模型持续更新

1. Bootstrap：获取规则、时钟、市场有效性，构造原始来源与 canonical 事实。
2. Warmup：真实行情维持 L2、Hawkes 记忆、联合后验、观测年龄与因果时间推进。
3. 没有合格 Release 时只做无发送采集及非热路径的真实样本统计/显式构建；短预热不足以证明 Hawkes/自有执行核已识别，不允许模板数值填充。需要长期训练证据时独立保留可溯源样本，**不要把 60 秒 Debug 环当成模型数据集**。
4. 最终 Release 固定模型合同 M（观测/执行/价格/漂移核、后验表示、动作支持、绝对 T/g、风险/学习资源）与作用于真实联合 b(Z,Θ) 的**唯一净财富 continue value**及其作用域/误差。**正常收到 Fill、未成交或私有消息只更新 b、账户和 r，在同一 V^M 内继续决策，不逐笔重发 Release。** 模型语义、估值支持、后验表示、T/g 或资金委托变化时，非热先取得前瞻证据、相容价值/误差、未决订单后验迁移与风险准入，再依授权原子发布；真实订单/WAL/现金与已用预算不回退。**当前旧 CLI/Release 不证明已实现这套机制。**

离线发布步骤在 `exchange-offline`（`--no-default-features --features offline-tools`，不含发送入口）：`export-training`（经生产 Session 读取 Shadow evidence WAL 或旧录制，导出已观测批次）→ `calibrate-release`（按 `Plan` 拟合声明的参数）→ `build-release` → `verify-release`。`mm-sim` 已删除。这些**当前命令**不会把输出自动提升为可交易 Release；生成式构建（`release_builder`）不再需要手写模板：

```text
exchange-offline release-plan --service config.json --mandate mandate.json \
    --spec spec.json --plan plan.json --gate gate.json        # 打印 modes / nodes
exchange-offline export-training --service config.json --spec spec.json \
    --evidence-wal evidence.wal --output dataset.json --scratch tmp/
exchange-offline calibrate-release --plan plan.json --dataset dataset.json \
    --output build.json --report report.json                  # 拟合、生成整个程序、计算误差项、写分量资格
exchange-offline build-release --input build.json --output release.json
exchange-offline verify-release --input release.json --dataset dataset.json --plan plan.json
```

`mandate.json` 是评估授权：绝对终点 `expires_ns`、窗口、每侧档数、可用订单数量 `order_lots`（列表：挂单、改量与保护性 reduce-only 都从中取）、库存、挂单偏移、网格点数、深度不平衡档数 `imbalance_levels` 与网格点 `imbalance_points`，以及**声明的先验**（各档前方市场排队量、指令延迟、单向生效延迟 `activation_seconds`、成交后位移），以及执行参数假设网格 `hypotheses`（每个假设缩放排队量与延迟，带先验权重；它们是信息模型的隐状态，在线滤波按真实自身成交、未成交生存和回执更新后验）和后验单纯形格点数 `posterior_cells`；路径损失预算 `loss_budget`（钱，由用户授权给定）与网格点 `loss_points`；保护性减险的穿价 tick 数 `reduce_cross_ticks`（减险是 reduceOnly IOC，穿过本侧最优价这么多 tick 主动成交，按 Taker 记账）；挂单偏移 `post_offsets` 按买卖方向相对（负值排在 touch 后面：更低的买价、更高的卖价）；`next_funding_ns`（真实 premiumIndex 的 `nextFundingTime`，授权终点必须早于它，资金费不进入求解问题）。还有 `fill_notification_seconds`（自身成交私有通知相对其公共成交的声明上界，在线核对，超出即模型故障）与 `maximum_level_share`（动作支持域：自身订单在所加入价位的最大占比；第 1 档不提供改善最优价的偏移）。`ladder_ticks`：同侧后续订单固定排在前一张后面这么多 tick，所有档位由每侧一条价格轴定价（价值域不随档数增长）；撤单只撤第一张或最后一张；在线订单偏离阶梯即 OutOfDomain。成交量分档 `schema.trade_lots` 必须是 2, 3, …, K（每个有限档只含一个数量，扫单与 Memory 跳跃精确；≥K 为几何尾部）。导出数据集必须带每条记录的官方 Mark（`mark_ticks`），旧导出需重导。先验不能由公开数据识别，所以生成的 Release 不写任何动作资格，只能做诊断 Shadow，不开新增风险。`gate.json` 要装进服务配置的 `core.fee_gate.adverse_selection`，它和 Release 指向同一个位移估计，且格子为空：内核费用门控会扣住所有报价。`release-plan` 打印的节点数决定能否在目标机上求解（东京 2 核主机目前每侧一档量级可行，多档需要更大机器或求解器并行化）。从真实自身订单反馈到动作资格、持续后验与原子发布仍未实现。

## 按动作 Readiness 与统计状态恢复

最终设计 §9.7–9.9 不允许用“启动/重连后等满 warmup_ns”证明统计成熟。应分别核验实际观察、联合信念/缺失历史价值误差、当前 M/T/g 的价值域、具体动作支持和真实权限；没有来源与适用界则明确 Unknown，仅阻断受影响新增风险，继续保护取消/核账。故障次数不代替故障解除；行情/账户新鲜度、保护 deadline 和退出时限仍保留。

重启应保留可核验的模型/β身份、后验与每个参数假设的 Hawkes 记忆、交付/标签成熟水位、真实订单/资金/已用资源和原绝对 T/g。兼容时恢复并补消费真实遗漏观察；不能把停机无记录当作无消息生存。模型/表示/β/时钟不兼容或缺口影响未知时先安全拒绝，再重过滤/显式重建，不默默丢掉统计状态。权限、私有健康、发送租约/deadman 与旧 Proposal 不从 checkpoint 自动恢复。本分支已删除固定统计等待/次数准入和先验重置；重启快照单独保留且不激活。完整重过滤/已核验迁移/重新激活仍未实现，保持 ModelUnavailable。本段不是已部署证据。

输入格式为 State schema 15 / Release schema 4（schema 4 起 Release 携带真实数据分量资格，安装与构建同用 `ModelRelease::admit`）。旧 checkpoint 或携带 warmup_ns/maximum_rewarms 的发布合同须明确拒绝，不可手改版本号继续使用；保留全部旧 WAL/制品与真实资金证据，另行按相容历史重建。Frame.wall_time_ns=0 表示来源未记录墙钟，不可用于计算交易所到本机延迟。status 的 public_sources/gap/history_incomplete、missing_public_sources、missing_authority_sources、last_action_readiness 与 readiness_disposition 明示缺失和最近一次候选结论；None 有效期并非永久合格。

#115 已过时（单槽、滚动时钟、固定延迟假设），不合并、不运行其自动重载/安装脚本。通用 export-training → build-release → verify-release 能力保留，但文件可重建、分量留出评分或数值检查不代替完整动作域、联合参数/执行/财富资格、固定 T/g 与真实权限。统一完整 Shadow 验收前不部署此分支。

## 绝对经济时钟、模型迁移和零新单原因（最终要求；当前入口未必实现）

- **T/g**：用户 RiskMandate 声明本次经营的绝对截止 T、撤单/核账/库存清算及失败/延迟分支 g。T 后不得正常新增 Maker 风险；终端资金、未知订单与费用确认可以晚于 T。没有 g 的清算合同，不得用滚动期限代替。
- **数值时钟**：QVI 数值窗口 H 不能重新授予经营时间。每次决策记录 T−t；若计算窗口在 T 前截断，须接回同一 T/g 的合格继续价值。现有 `Clock.decision_time` 的重新映射语义仍未在固定终点下验收。
- **后验与版本**：真实 Fill、未成交、CancelPending、行情和延迟在同一 M 内移动 b 并读取已覆盖 `V^M(t,X,b,r)`；改变观测/漂移律、后验 schema、T/g/风险或适用域才生成新模型合同。新版本须重过滤可追溯历史或可靠映射全部活动/UNKNOWN 订单后验；迁移失败冻结受影响新风险，继续保护/对账。模型回滚不能回滚账户、WAL 或已消费预算。
- **资格**：QR-Hawkes/通知延迟等单分量留出通过不代表真实多层订单的部分成交、条件价格、共同仓位和可清算财富可信；动作必须按价格/量/时段/持仓/延迟/支持范围分别准入。
- **真实自身订单资格**：风险动作的 Release 必须逐动作绑定实际订单存活/策略性删失、部分成交、CancelPending、通知延迟、成熟价格和可清算净财富证据 hash，并覆盖绝对 T。公开 L2 队列上界和 Shadow 候选不能填充这些资格。
- **历史重建**：缺口识别和迟到历史成交是本机实际收到时刻的不同观测；Release 必须分别发布其观测律。支持时按 Core journal 可用顺序重滤，不支持时保留统计快照并维持 ModelUnavailable，绝不重置先验。
- **固定期限**：能新增风险的 Release 必须 `clock=None`，值函数终端切片与授权 `expires_ns` 完全相同；滚动/递推时钟只能用于不具新增风险资格的研究制品。
- **无新单原因与候选误差**：区分 `EconomicWait`、`ModelUnavailable/DecisionUnidentified`、`OutOfDomain/ComputeDeadline`、`AuthorizationDenied`、`ProtectiveActionRequired`；候选内部数值/排序误差与候选外 scope gap 分开记录，缺外界时不称全局最优。已存在危险挂单必须优先执行风险职责而非默认 Wait。

## 真实执行、故障撤单与恢复

**本仓库尚未交付已验证的“一键 Real”部署。** 本次文档修改不授予任何账户写操作。最终启动必须：

1. 验证 Linux 发布身份、配置/模型/真实规则、资产、账户/委托权限；取得独占发送 term，校验并恢复 WAL/私有/REST 重叠事实，确认未知与外部订单。
2. 在任何新增风险订单之前由交易所 API 成功建立 `countdownCancelAll`，并确认健康许可的续期。独立 watchdog 的 fencing 和紧急 Cancel All/查询权限必须事先验证。
3. 新单必须取得精确资金/限额预留、风险与模型有效性及 **durable-before-send** 凭证；发送结果不明必须保留 UNKNOWN，不凭超时重发。
3b. `core.mandate`（RiskMandate）必须由用户显式写出：`expires_ns`（绝对授权终点 T）、`quote_sides`（`{"bid": true, "ask": false}` 等）、`max_absolute_quantity_atoms`（净可达）、`max_gross_quantity_atoms`（|仓位| + 双侧全部剩余订单）、`max_holding_ns`（非零仓位最长持有）、`exit_policy`（终端处置 g 的身份）。任一缺失或 T 已过、超持有期、超总敞口时内核拒绝一切新增风险（保护性撤单/减险不受影响）；示例配置故意不写，避免默认授权。
3g. 路径风险锁存（§4.3/§6.5）：`core.mandate.max_exposure_atom_ns`（方向敞口时间预算 Σ|仓位|×ns，必填，用完锁 `exposure_budget_exhausted`）；仓位保证金缓冲一旦跌破要求即锁 `margin_buffer_crossed`，缓冲恢复也不自动解除，需运维复核后清除。持仓时钟、敞口消耗与越界锁存都在内核事件应用中派生，重启回放得到同样状态。生成器的 `failed_exit_probability` / `failed_exit_ticks` 声明终端退出失败/延迟分支，计入平仓成本；强平/ADL 仍未建模。
4. 正常 stop、程序卡死、信号、WAL/磁盘/网络/行情/私有账户失效都要 `FreezeNewRisk → FenceSender → CancelAll(ordinary + applicable algo/conditional) → Query/Reconcile → Approved ReduceOnly Exit → Verify Clean/Unclean`。没有真实查询/最终成交证据不得宣称无挂单。代码现状：停机或 watchdog 接管时，曾有真实执行的会话由 Core 发出 `Work::CancelAllVenue`，依次 `DELETE /fapi/v1/allOpenOrders` 与 `DELETE /fapi/v1/algoOpenOrders`（作为 service write 记入 WAL）；对账同时读 `GET /fapi/v1/openAlgoOrders`，有任何条件单即锁 `conditional_orders_open`；有资金的 Clean 还需两次撤销都在本次停机内确认、且之后读到条件单为 0。未在目标机验证。
3c. 部署（§15.6）：在与服务器同架构的 Linux 构建机运行 `deploy/bin/mm-release-build.sh --out DIR [--model-release FILE]`，得到不可变 `DIR/<release_sha>/`（二进制、launcher、systemd 单元与 `manifest.json`：源码 commit、Cargo.lock/二进制 sha256、rustc、目标三元组、模型 release sha）。上传后在服务器运行 `deploy/bin/mm-release-install.sh --release DIR/<sha> --switch`：核验每个 sha 与主机架构，复制到 `/opt/mm/releases/<sha>`，原子切换 `/opt/mm/current`；`--rollback SHA` 只切回二进制，不回滚订单/账户/WAL。服务单元：`mm-shadow@`（无发送）、`mm-real@`（只有 `/etc/mm/<实例>.authorization.json` 的 `config_sha256` 等于当前 config.json 的 sha256 才启动，失败不自动重启）、`mm-watchdog@`（独立接管、撤单清扫、核账，不报价）。脚本从不启停服务；升级顺序：停 Real（撤单/核账）→ 切换 → Shadow 核对 → 用户另行授权后才启 Real。`mm-install.sh` 只用于非生产开发机（`--build-here`）。
3d. 只读状态：服务每秒最多一次把 Core 状态快照原子写到状态目录的 `status.json`；`exchange-connectors --venue … --symbol … status --state-dir DIR [--watch]` 只读该文件（`--watch` 每秒刷新），不连接服务、控制 socket 或交易所，没有任何控制权限。
3e. 自身订单学习证据（§6.3/§9.2）：Core 从每次提交的事件派生记录（决策时冻结的完整 Proposal 与信念/特征、每个指令的状态变化、订单生命周期、每笔成交及费用、成交后 1/10/60/300 秒的官方 mark），不进 WAL；服务每轮写入 `<状态目录>/learning/evidence-<启动ns>-NNNN.ndjson` 并 fsync，按 64 MiB 轮转，独立于 60 秒 Debug 与恢复 WAL，不自动删除；总量 16 GiB 时停止写并在 runlog 报告。Shadow 没有自身订单，只有评估记录。
3f. 运行中换模型（§7.6）：经 owner-only 控制 socket 发 `{"ReplaceModel": {"path": "...", "sha256": "..."}}`。内核从当前模型的先验记录起，用新模型亲自重过滤日志中的全部连续证据，成功后原子激活新模型与其后验；要求同一绝对 T、没有活跃订单或在途指令、历史中没有旧模型下的决策（跨自身动作的重过滤没有已证明的形式）。失败时模型、后验、订单、账户、WAL 都不变。
5. 独立 watchdog 不能在主程序失效后一直续期 dead-man，也不可以扩大敞口、启动第二策略或盲目平仓未知方向。交易所不可达时继续标注 `ExchangeUnreachable / ResidualOrders / ResidualPosition / Unclean`。

**取消全部活动订单不等于净仓位为零**；适用的 reduceOnly/MARKET/IOC、资金及退出成本须由用户委托和真实交易规则批准。软件版本回滚也不会撤销已经成交的交易。

## 日志、误差分析和延迟

| 数据 | 要求 |
|---|---|
| 每次模型决策的时间链 | `t_receive / decode / book / observe / belief / qvi / proposal / admit / durable / send / ack / private / reconciled`，本地耗时用单调时钟，外部时钟保留偏差/不确定区间 |
| 正常全量 Debug | **默认 60 秒**、可配置 30–60 秒；另有条数/字节/磁盘界，避免无限数据平台。若磁盘全坏，停止新增并交独立保护 |
| WAL/资金事实 | Durable Intent、订单/成交/费用/Funding、账户/UNKNOWN、保护授权/恢复水位，按未决状态及合规留存；**不受 60 秒覆盖** |
| Incident Bundle | 自动冻结模型预测残差、支持外、订单竞态、WS 缺口、尾延迟、WAL/磁盘/预算错误的事前/事后窗口及可疑层级 |
| 性能 | 目标 Receive→Proposal P99.9 ≤5ms；Receive→Admitted Send P99.9 ≤10ms，**均未证实已达标**；还需 ACK/私有/核账、WAL、模型分阶段直方图 |

事故报告保存 `incident_id`、实际证据、模型/代码/规则/账户身份、第一处分歧、预测/观测与错误/风险边界；报告的怀疑原因不等于已修复，**不能单凭事故触发改参**；真实长期学习可按最终 §9 的前瞻校准与模型/价值一致性受控发布。长期自身订单暴露/删失/成熟标签独立于 60 秒 Debug 和恢复 WAL 保留。所有日志必须去除密钥、签名 URL 和账户隐私。

## Linux 构建、安装、升级

在本地完成开发审查和 Mathematica 数学推导；使用匹配目标架构/ABI 的 Linux 构建环境与锁定 Rust 工具链/Cargo.lock 产生不可变 Release。上传版本目录、验证二进制和模型 SHA、原子切换 `current`，目标服务器只做真实 Shadow、手动批准 Real、保护/恢复；不在繁忙交易主机编译、不建 CI 或 Kubernetes。

建议路径布局（目标，当前安装器**未**全部实现）：

```text
/opt/mm/releases/<build-sha>/        immutable binary + manifest
/opt/mm/current                      symlink to approved release
/etc/mm/                             instance + credentials, restricted
/var/lib/mm/model/                   approved model release
/var/lib/mm/state/                   durable WAL/checkpoints
/var/lib/mm/logs/rolling/            bounded 60-second debug
/var/lib/mm/logs/incidents/          retained failure bundles
/var/lib/mm/logs/reports/            metrics and true-account reports
```

**截至 2026-11-16 源码审查：** 部署脚本已具 Shadow/Real/Watchdog systemd 和不可变 Release 目录，但安装器存在不等于真实端到端验收。当前 mm-real-run 的 private=false 条件与 Core Execution 要求 private=true 冲突，必须由 #112 修正、#54 复核；修前 Real NotVerified。完整 QVI Shadow、保护和尾延迟仍未有最新 Linux 证据。旧服务/配置清理前不得删除或回滚真实 WAL/未决订单。

## 最小人工验收记录

统计恢复开发分支使用 State schema13，重启保存非激活统计快照而不授予新单权限。旧schema checkpoint拒绝启动时不能删除证据/直接创建新WAL来假装订单或仓位为零；只有在独立核对真实订单/账户/未决命令与保护归属后，才按明确升级方案处理。历史WAL若含旧版“Restart后自动ObservedPrior”的语义，不得假定可在新版无差别重放；必须显式核验并在不兼容时拒绝，保留原始证据。当前尚无获准的统计快照激活/时钟与缺口迁移入口，所以含模型的重启继续ModelUnavailable；不要用等待时长或重新写prior绕过。完整系统验收前不部署该分支。

不跑 GitHub CI、不新增大型测试系统。每个关键变更在目标 Linux 上按影响范围留下 **真实执行过的** 记录：提交 SHA、模型/配置 SHA、主机/内核/CPU、时间、实际 Binance 公开或获授权私有事实、命令、接收/决策/发送延迟、账务/UNKNOWN 与 Cancel/Watchdog 结果、人工权限与未验证项。数学证明、历史模拟或代码浏览不等于实网状态机已核验。

对于故障语义，只核对确实可能损失资金的最小必要项：快照缺口、事实/费用不确定、撤单期间成交、ACK/UNKNOWN、部分成交、WAL 前后断电、fencing 接管、失联时交易所 dead-man 与最终活动订单核对。无法证明则让 Real 维持禁止新增状态，不用真钱赌未知行为。


## 2026-11-16 新增：Release 激活与目标机真实验收

1. #112 提交不可变 binary/source/model/value/data identity；从最新已 durable 的状态检查绝对 t、同一 T/g、H^(θ)/b(Z,Θ)、在途订单和 UNKNOWN、已消费 r、全部动作资格与账户权限。无法相容重过滤或超域则拒绝激活，不回滚账户/WAL/预算；旧 Release 若已失效，也不得靠拒绝新版本继续普通新增风险。
2. #109/#111 在真实无发送 Shadow 记录最新代码与模型 SHA、Market/Belief/ActionSupported、拒绝原因、真实多档/aggTrade/mark、交付水位、Catalog/Posterior 节点、Peak RSS、全阶段 P50/P95/P99/P99.9。没有完整模型的旧 Recorder 仅支持公共采集证据。
3. #54 只在另获许可的账户环境验证 private/account、ORDER_UNKNOWN、Fencing Term、Deadman、普通及适用条件/Algo 订单、晚到 Post/Cancel 与真实残余仓位。CancelAll 不能宣称立即没有活动订单或库存。未授权不得下单或主动触发危险故障。
4. #108 复核已实现的 one-way/single-asset/ISOLATED/isAutoAddMargin=false 真实 API 查询，外部配置/逐仓资产变化必须使源事实失效并禁止新增风险；首次启动检查不是永久授权。
5. #111/#91 测真实 WAL sync、锁等待、私有消息、日志保留和长期订单学习恢复；没有证明磁盘是瓶颈，不建立第二 WAL 架构。若异步化，Risk 发单仍需 durable_seq；Cancel/Reduce 不能无条件跳过必要持久化。
6. 从现有 verify-release/Core 入口执行 §14.3 的定向确定性账务/数值/公私成交去重/WAL 恢复检查，并记录实际执行命令、环境、代码/模型 SHA 与结果。没执行过即 NotVerified，不建 CI/模拟器。

**适用性：** 以上是部署和检查合同，不是已经执行过的命令或已经通过的实盘验收。
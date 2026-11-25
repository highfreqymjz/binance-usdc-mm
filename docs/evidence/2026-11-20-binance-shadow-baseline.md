# Binance BTCUSDC 无发送 Shadow：真实基线验收

> 历史归档。下文保留当时的版本、命令与实测结果。当前系统按[最终设计](../FINAL_SYSTEM_DESIGN.md)运行，历史流程不进入部署或验收。

**结论：`ShadowOperational = NotVerified`。** 现有系统的真实公共数据采集已有历史运行证据；尚无一趟同版、有真实来源且经完整验证的诊断 ModelRelease、从 Binance 行情推进到 Rooted QVI 决策日志的运行。此次现网检查止于公共 REST：2026 年 11 月 20 日 21:06:11 EST，官方 `GET https://fapi.binance.com/fapi/v1/exchangeInfo` 返回 **HTTP 451（restricted location）**。最初沙箱内请求未能解析 DNS，获准出网后得到该 HTTP 响应。没有换端点、代理或远程跳板继续采集，没有启动生产服务、访问私有接口或授予发送权限。451 是访问条件拒绝，不是模型缺失、数值失败或经济等待。

## 1. 此次实际执行了什么

- 基线 `df8d431d208f3f701ed3912981aedecf006d5be4`，当时工作树有 63 条状态记录；编译的是归档的工作树快照，**不是 clean HEAD 或目标机 Linux 发布包**。Darwin arm64 / rustc 1.99.1。`cargo build --locked --offline -p exchange-connectors --bin exchange-connectors` 和 `cargo build --locked --offline -p exchange-connectors --no-default-features --features offline-tools --bin exchange-offline` 均通过；这是本地 Debug 构建，不是性能验收。没有改连接器、订单簿、Hawkes 或 QVI 代码。
- 启动器反例 **8/8 拒绝**：private、execution、control socket、缺 runlog、binding/Core 两处各有一个发送 capability、模型文件缺失、模型 SHA 不匹配。启动器反例使用 `/usr/bin/false` 作为下游，预期由启动器先返回 78。Rust 二进制另验证了 private、control socket、缺 runlog、明确指定的模型文件缺失、SHA 不匹配；均退出 1，未创建 Core/Evidence WAL 或 control socket。这些是本地启动负例，不是目标 Linux 数据会话。原样模板在前三个直连负例中先报 `missing service request costs`；仅为离线负例补齐生成器已有的 request-cost 结构后才命中 Rust 的相应 Shadow 门禁。未把模板或负例配置用于现网或拟合。
- 检查了本地归档和临时目录的可用文件，找到了旧 Linux 核验输出、清单和摘要，**未找到可直接用于本次冻结的原始 Core/Evidence WAL 全链、有效评估委托和实测部署执行延迟的完整输入集**。没有构造占位参数、没有运行拟合或宣称有 `verified.json`。在线 `ModelRelease`、Kernel/风险/终点身份与配置哈希均无本次实例可报告。

## 2. 逐环验收

| 环节 | 状态 | 可复核的证据与边界 |
|---|---|---|
| Binance Raw → Canonical：来源、顺序、缺口、时间 | **历史部分通过；连续性未通过；当前未验证** | 历史 Linux 真实 BTCUSDC Evidence WAL 两段 100,699 条，覆盖序号 1–100,699，工具验证链完整；其中 100,563 条公共行情，交易所事件时间 2026-11-17 **14:35:00.345–14:53:51.100 EST**。同一旧采集报告有 38 个 session、2 条 ingress overload 故障、12 次 Evidence WAL 存档顺序中的 receive 时间回退、1 次时钟跳变、1 次服务器时间不确定度超界，旧运行摘要另有 2,051 个 shed records。WAL 完整只说明已写入记录的链完整；多来源的文件顺序回退也不能单独证明某条 WS 的事件时钟倒退。此次未取得新 WS 样本。 |
| Canonical → Core State / L2 | **历史应用和全重放通过；当前未验证** | 历史 Core 清单含 100,651 个 `EvidenceApplied` 和 6 个 `BookInvalid`；另一旧版工具在目标 Linux 上全重放至 101,950，`consistent=true`，无断段/破损尾；旧 v27 checkpoint 与验证工具的 v88 不兼容，结果来自全重放。Raw 报告的 3 份 snapshot / 5,261 个 depth delta 中，4,691 个被计为 snapshot 前到达，bridge failures 和记录到的 depth 序号 gaps 均为 0。以上不能证明一直有可用簿；历史书流最长沉默约 539 秒。 |
| L2/真实事件 → QR-Hawkes Memory | **NotVerified** | 已找到 `Session::apply_frame` → 带 `joint` 的 `EvidenceApplied` → Core 联合更新入口；模型观察映射区分新事件、重复、历史重建与元数据。没有同版、加载 Release 的实际事件前后记忆样本；不能把 Core 的 applied 计数当作 Hawkes 更新数，或把首个 `ObservedPrior` 当作激发更新。 |
| Joint Posterior | **NotVerified** | Core 拒绝非法质量、无支持物理路径及归一化丢失正支持，并检查总质量；这是源码契约。未观测同一 Release 下持续更新的归一化误差、likelihood、路由/跳过/拒绝数和重过滤恢复。 |
| Rooted QVI → Candidate / Refusal | **NotVerified** | 有明确的在线入口 `Engine::observe_continuous` → `propose_observation` → `window::decision`，使用实时后验，返回诊断 `Proposal`，不建订单。没有观察到实际域内的候选评价或域外/数值反例。本轮没有发起在线 QVI；不能把缺模型或 HTTP 451 计为 QVI 拒绝。 |
| Shadow Decision Log / 硬无发送 | **启动拒绝反例通过；完整运行未验证** | `mm-shadow-run` 检查两处 capabilities 并清除签名环境；`daemon` 拒绝私有/执行/控制配置，交易 driver 只在有 execution 时构造，公共请求仍可走预算化读取。`DecisionShadowEvaluated` 在候选上写 `send_authorized=false`、Release、Core seq、solution hash、区间和 readiness。**无同版、带模型目标机实例的 Send=0 / Fill=0 闭环证据**；启动负例不能代替这项验收。 |
| Receive → Decision / Proposal 性能 | **NotVerified；发现采样缺口** | 当前真实跑数不存在。历史约 3,327 ms 的 P99.9 是 `exchange_time.latency_above_floor_ms`，不是 Receive→Decision／Proposal。本轮不报告后验/QVI/Proposal 分位数、决策率、ComputeDeadline、目标峰值 RSS 或 backlog 的伪造值。 |

## 3. 补齐运行证据前，不能把现有报表当作完整验收

1. **阶段归因。** `stage_marks` 定义了 Observe / Belief，但快照只有枚举与 runlog 映射，没有对应的实际 `stamp`；Book 的 stamp 又在可能包含联合更新的 `EvidenceApplied` 之后，不能当作纯 L2 耗时。`Session` 的 Shadow 分支在 `ComputeDeadline` 返回 `None` 后仍盖 `Proposal` 时间戳，会把无 Proposal 的计算混进 Receive→Proposal。`begin_if_idle` / `finish` 按处理轮记录“最老输入至最后阶段”，不是逐事件配对；`mm-report.py` 输出各窗口分位数的最大值，不是整趟样本的合并分位数。
2. **逐决策留痕。** Session 用单个 `Option<Proposal>` 暂存结果，daemon 一轮取一次；同轮多次评估时前一个结果可被覆盖，或者由后续错误清除。`ComputeDeadline` 在 Shadow 分支累加计数但不写该次的具体原因。仅看 `decision_shadow_evaluated`、窗口计数或最终 status，无法把每次 QVI 的身份、结论和耗时一一对齐。修正应限于采样和分类，不改经济判断。
3. **分开记录原因。** 未加载 Release：`ModelUnavailable`（公共观测模式，无 QVI）；Release 已装但域外：保留具体 support reason，现有 Session 也可能记为 `ModelUnavailable`；传播/归一化等失败：保留 `ModelFault` 及原因；计算资源耗尽：单独 `ComputeDeadline`。只有通过观测/后验/价值证据、有可比的经济界而选择等待才计**经济等待**。路径风险未识别与已评估的风险拒绝应区分，保留风险子证书及其阈值/原因；`observation-only evaluation has no send authorization` 是 Shadow 的固定状态，既不是风控拒绝，也不是经济等待。现有 Shadow 日志含嵌套 `readiness`，未提供可直接验收的逐决策互斥分类。

### 2026 年 11 月 20 日晚间复核

- 本机再次访问官方 `exchangeInfo` 得到 HTTP 451。项目既有 Linux Shadow 主机在 11 月 20 日约 22:17 EST 从部署环境访问同一官方接口得到 HTTP 200。该主机上的常驻 BTCUSDC Shadow 处于运行状态，状态水位为 3,304,504，订单及仓位计数为零，发布状态为 `model_missing`。独立诊断目录的状态水位为 12，同样为 `model_missing`，其现存 runlog 无 QVI 决策条目。
- 主机持有正在追加的分段 Core/Evidence WAL 和归档。本次对项目服务、部署、用户工作目录及临时目录的有界只读检索未找到评估委托、实测执行延迟或通过验证的诊断发布。真实数据采集已具备可访问的部署环境，冻结和完整 QVI 验收仍待对应输入。
- 当前源码按每次 Shadow 求值保存结果，随对应入站记录或定时复核发出。成功行绑定 Core 水位、发布、联合解和单调求值耗时。超过诊断负载上限的候选及遗漏行使用 `decision_shadow_detail` 关联，无法容纳的单条记录标记 `diagnostic_oversize`。入站延迟按记录采样，`Proposal` 仅在成功时记录。Observe 和 Belief 的独立阶段时标仍缺，现有部署日志属于较早的二进制。

### 同水位封存快照

2026 年 11 月 20 日 22:23 EST，从常驻采集的封存段复制出独立快照，源服务持续采集。对齐后的输入位于 Linux 主机 `/var/tmp/mm-qvi-wal-prefix-drp_wjv8/common-cut-c9fmoj32`。目录内有服务配置、完整 Core 和 Evidence 前缀、验证报告和逐段 SHA-256 清单 `common-cut-manifest.json`。

- `wal-verify --full-replay` 从 Core 记录 1 重放到 **1,210,349**，`consistent=true`，无缺段或残缺尾。`evidence-report` 从记录 1 验证到 **1,197,881**，`complete=true` 且 `verified=true`。两条链的最后一条入站记录同属连接 epoch 4，接收时间为 `1795231295757148697` ns。Evidence 在独立目录中按该帧的原始字节截取前缀，再验证完整哈希链。
- 对齐后的 Evidence 有 45,969 条深度增量、1,116,330 条最优价、29,848 条聚合成交、4,892 条标记价格更新和 5 份订单簿快照。Core 有 1,197,845 条 `EvidenceApplied`，自身订单尝试及成交为零。封存配置为 `private=false`、无 execution 和 control socket，两处合约的发送能力均为 `false`。
- 已部署验证工具来自 `d04c4feb0b264ea05b2dc60288ff576213c7d40d`。服务配置的 Core 委托有风险预算，`expires_ns` 为空。Git 历史中的 `deploy/warmup/mandate.json` 使用旧时钟与模型结构，延迟来源为 TCP connect 和本机 apply，且注明未识别交易所接单。当前冻结仍缺绝对 `T/g` 的评估委托及实际自身订单执行延迟依据。尚未生成 `verified.json`。

- 续查确认 Linux 常驻 Shadow 仍为 `active/running`。配置显示 `model_release_file` 未设置、`expires_ns=null`、`private=false`，无 execution 或 control socket，Core 与 binding 的发送能力均禁用。对齐快照中可读到 `common-cut-manifest.json`。在该快照及常用发布目录未找到 `verified.json` 或评估委托文件。

## 4. 下一优先动作：在获准的目标 Linux 冻结输入，完成一趟带诊断模型的硬无发送 Shadow

1. 冻结同一真实 Binance 数据运行的官方规则、配置、停止后的完整 Core/Evidence WAL 及所有续段，提供既有评估委托（固定绝对 T/g 和风险预算）和实测部署执行延迟。先验证旧 WAL 能否由所选工具完整读入、连续区间是否满足训练要求；若不满足，只能在经确认可用且获准的部署范围内重新采集，不能把断口标为连续覆盖或用 451 的替代路径。旧公共数据不支持自身成交、执行延迟或私有风险参数的识别。
2. 用已有 `mm-freeze-diagnostic.py` 执行 `release-plan → export-training → calibrate-release → build-release --diagnostic-only → verify-release --diagnostic-only`。验收 `verified.json`、`production_admitted=false`、完整重建/校准重算、数据和 Release SHA、时间水位、`joint-support.jsonl` 指纹，以及已拟合/先验/无样本字段。未受证的项保留 Unknown；禁止弱化生产门禁。运行手册第 1、4 节目前对诊断加载表述不同；快照中 Shadow 验证结构，Real 仍强制生产 admit。
3. 同一不可变 Linux 包、独立数据目录、`private=false`、无 execution/control、两处 capabilities 全 false，用 `model_release_file` 路径与 SHA 运行。先补上述观测缺口，让同一 source/epoch、Core seq、后验/Release 身份串完整因果链；用本机单调时间分别汇出 Receive→Decode、Book、Observe、Belief、Decision（含失败）和 Proposal（仅成功）的 n/P50/P95/P99/P99.9，并附 backlog/shed/ComputeDeadline/RSS、风险细分、日志丢失数及 runlog 与 WAL 的 Send/Fill 双重核对。Receive→Proposal P99.9≤5 ms 只有在带模型有效样本真实采到后才能判断。通过标准不是必须出现可交易动作，而是有实际后验推进，并能复核真实状态上的候选评价或具体拒绝。

## 证据位置

- 本次：[证据目录](</Users/jackyzhang/Desktop/high freq/binance-usdc-mm/data/local-archives/shadow-baseline-20261120>)、[公共 REST 探测](</Users/jackyzhang/Desktop/high freq/binance-usdc-mm/data/local-archives/shadow-baseline-20261120/public-rest.log>)、[启动器负例](</Users/jackyzhang/Desktop/high freq/binance-usdc-mm/data/local-archives/shadow-baseline-20261120/preflight-negative.jsonl>)、[Rust 门禁负例](</Users/jackyzhang/Desktop/high freq/binance-usdc-mm/data/local-archives/shadow-baseline-20261120/binary-gates.jsonl>)、[证据 SHA256SUMS](</Users/jackyzhang/Desktop/high freq/binance-usdc-mm/data/local-archives/shadow-baseline-20261120/SHA256SUMS>)。归档含源码快照、逐文件哈希、构建日志、二进制指纹及反例脚本，不含账户密钥或私有数据。
- 历史（不计为本次运行）：[Evidence WAL 报告](</Users/jackyzhang/Desktop/high freq/binance-usdc-mm/data/workspace-archive/C-evidence/d04c4feb0b264ea05b2dc60288ff576213c7d40d/evidence-report.zJWMPF>)、[Core WAL 全重放](</Users/jackyzhang/Desktop/high freq/binance-usdc-mm/data/workspace-archive/C-evidence/d04c4feb0b264ea05b2dc60288ff576213c7d40d/target-wal-verify.log>)、[旧实例配置/丢弃摘要](</Users/jackyzhang/Desktop/high freq/binance-usdc-mm/data/workspace-archive/C-evidence/87ba63e6c9be323663ac96e44ad00e6808349c75/server-input-inventory.json>)。
- 检查入口：[daemon.rs](</Users/jackyzhang/Desktop/high freq/binance-usdc-mm/crates/exchange-connectors/src/daemon.rs>)、[session.rs](</Users/jackyzhang/Desktop/high freq/binance-usdc-mm/crates/exchange-connectors/src/session.rs>)、[service.rs](</Users/jackyzhang/Desktop/high freq/binance-usdc-mm/crates/exchange-connectors/src/service.rs>)、[Core engine.rs](</Users/jackyzhang/Desktop/high freq/binance-usdc-mm/crates/mm-core/src/engine.rs>)、[qvi_runtime.rs](</Users/jackyzhang/Desktop/high freq/binance-usdc-mm/crates/mm-core/src/joint/qvi_runtime.rs>)、[mm-report.py](</Users/jackyzhang/Desktop/high freq/binance-usdc-mm/deploy/bin/mm-report.py>)。

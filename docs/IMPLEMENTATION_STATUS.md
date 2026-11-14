# 当前实施状态

本页对照 [最终设计](FINAL_SYSTEM_DESIGN.md) 记录源码现状。仓库处于清理和整合过程中；源码路径、编译检查、真实数据证据和账户/主机验收分开记录，不把代码存在或合成样例写成实盘验收。

## 源码能力与缺口

| 范围 | 源码中可确认的能力 | 尚未满足的完成条件 |
|---|---|---|
| Binance adapter | Binance public/private wire 解析、REST/WS、registry、能力合同、规范化事实和单写者执行门；生产配置统一使用 `execution::Binding` | Session、Driver、MarketAdapter 不含单值 Venue 的协议分支；保留的绑定/客户端一致性检查用于拒绝身份错配。目标账户及主机上的恢复/停机证据未提供 |
| 单一账本与执行 | Engine、订单状态、账务、WAL、预算、fencing、恢复状态和风险门 | 需逐条核对 §15 的 admission、重启和故障语义与真实调用路径；目标账户及主机上的恢复/停机证据未提供 |
| 市场输入与规范化 | Binance 录制读取、协议解码、canonical Book、精确单位、序列/快照处理；旧非 Binance 录制/回放分支及归档样本耦合测试已删除 | 录制数据上的真实连续性、时钟和主机容量证据尚未提交 |
| 模型与离线求解 | CLI `mm-sim-replay calibrate-release` 只接受通用 `mm_sim::release_calibration::Plan`，可声明 diffusion、mean-reverting/OU、Hawkes、延迟、观测似然及 adverse-selection 目标；显式拟合目标无数据时拒绝产出 `ReleaseBuild`；`build-release` 生成 `ModelRelease`，`verify-release` 校验/重建；旧 quote-edge CLI/专用拟合器已移除；Core 执行目录能枚举重复同侧 ranked slots、多个订单总量及 Post/Cancel 状态（含 Cancel Waiting、Prepared、Attempted 和订单完成后仍未决的命令），并按联动未完成数量检查同侧库存边界；release 校验还要求执行 catalog 的全订单手数和库存范围落在声明的 support 内 | `release_calibration::Plan` 仍要求调用方提供完整 `ReleaseBuild` 模板，尚无标准完整联合模型构造/校准发布链；Catalog 暂不支持 Amend/Reduce 模板，管理动作未覆盖完整有限执行状态；测试夹具是单数量合成 release，只用于工程管线测试；运行时多价位/多数量/多层模板未由标准发布器生成；完整 QR-Hawkes/非平凡联合后验/动作条件财富转移/队列延迟联合核、继续价值证书、时间外验证及目标数据证据仍未闭合，不能把现有模型标为最终完整模型 |
| 模型诊断 | 观测投影、内容批次、训练导出、预测/结果评分；录制和 QR-Hawkes/adversarial 生成帧由 `mm-sim::production_replay` 调度，进入同一 Binance Adapter、Session、Engine 决策入口；release 回放报告按决策区分 gate error bound 已知/未知并记录已知 epsilon 范围 | 实时只读消费和逐事件定位报告尚未闭合；gate 计数不能替代逐候选 Q−W、残差分解或数据校准；市场 gap 会持久写入 `ModelUnavailable`，能否重暖取决于 release 的 recovery contract；生成模型仍需独立校准证据 |
| 模拟 | `mm-sim-replay` 中的录制回放和生成 L3 回放都经生产 Adapter→Session→Engine→持久 `take_command` 准入。报告顶层 `provenance` 将录制公开行情标为 `recorded_public_counterfactual`，生成路径标为 `generated_synthetic_market`。Release 报告计数所有成功提交给虚拟 venue 的命令，并有界记录最多 256 条动作轨迹，包含命令 ID、提交时间、Proposal 关联、选择、价值/优势/误差界及 Core 序号；超限显式标记截断。每个 Release 回放提交 Core WAL 后从首条记录全量重放，并要求重建 digest 与运行中 Engine 状态一致；报告包含 WAL head sequence 和 state digest，不一致时拒绝出结果。录制回放使用 L2 队列界；生成回放使用与 `GeneratedMarket` 共用的 L3 真值簿。L3 成交以 Binance `ORDER_TRADE_UPDATE` 输入 `Session::private_at`，恢复会从虚拟 venue 的成交历史补齐未交付私有成交，再以独立 L3 现金、持仓和活动订单快照核对；初始恢复现金/持仓和后续 AccountHealth 现在也从独立 L3 执行账户读取。接受的 Post/Cancel/Amend/Reduce 通过生产订单状态解码和 `Session::confirm_order` 确认；L3 dispatcher 拒绝规范化 L2 Fill 或拒单 Receipt 形式，避免绕过 Binance 私有解码和 REST outcome classifier。可配置的确定性丢回报故障会使已接受命令进入超时→UNKNOWN→订单状态查询→成交补齐→账户对账；无法证明的命令或对账差异仍显式失败并保留风险。状态查询不能证明未改变价格/数量的 Amend 是否已执行，因此该故障情形保持 UNKNOWN 并失败关闭，不能由虚拟 venue 的内部命令记录替代生产可见证据。已知的 Post-only 与无变化 Amend 拒绝通过 live outcome classifier | 当前录制格式只有 public/market 帧，不能提供原账户初态和私有报告，所以不支持原运行复现；缺少真实私有证据时只可作为反事实假设。生成帧是外生市场路径，不受策略订单反向改变；录制回放队列位置以 front/back 界表示，不能替代完整的局部联合 Bayesian 队列后验。故障注入目前覆盖接受命令的回报丢失和精确成交历史补齐，不覆盖损坏/缺页的 venue 成交历史、私有流任意丢帧及每一种 Binance REST 错误体；这些情况必须 fail closed。录制 L2 的账户健康仍是基于 Core 账本的显式反事实假设；生成 L3 健康和初始账户恢复来自虚拟执行账户，并非实盘证据。生成参数校准和真实样本外证据仍缺失 |
| 经济与容量 | 离线财富/费用计算、配对回放和 markout 工具 | 实际账户费率、funding/退出、连续封口、样本外收益/尾损和目标主机容量证据缺失 |
| 部署与运维 | 公开只读 shadow/census、服务配置、WAL/恢复和保护组件 | Binance maker 主服务、watchdog、制品/配置发布、升级回滚与目标 Linux 主机验收未形成完整交付 |
| 文档与样例 | 最终设计、运行手册、状态页、连接清单及示例配置 | 服务配置、CI 与部署仍未完成目标 Linux 主机上的端到端验收 |

## 先前验证记录与本次静态清理（2026-11-14）

- 生产执行使用单一 Binance adapter 和 `execution::Binding`；市场输入、私有回报、决策及虚拟执行均通过统一 Session/Core 流水线。历史回放和生成市场的完整闭环由 `mm-sim-replay` 提供。
- 录制与生成输入均进入 `mm-sim::production_replay`，共用 Core 决策和持久命令准入。生成输入在 L3 真值簿执行；L3 Fill 通过 Binance 私有事件 decoder。可选故障注入将已接受命令的回报丢失模拟为超时，先从独立 L3 成交历史补齐 Core 缺失成交，再查询订单状态并执行账户对账；任何证据不完整或不匹配均显式失败，不把余额差异当作成交事实。接受的 Post/Cancel/Amend/Reduce 使用 `confirm_order` 与订单状态 parser。模拟错误响应的逐端点 Binance 兼容性仍需审核。connector 不依赖 mm-sim；`mm-sim` 依赖 connector 的离线 Session/协议接口。
- 离线实验所有权已按最终职责迁移：`passive_replay`、`release_calibration`、`training_export`、账户经济评价及 markout/paired/calibration/export 命令归 `mm-sim` / `mm-sim-replay`；Connector 保留 Binance `binance_recording` 解码、Session/Adapter、WAL/证据及发布制品接口。`account-economics` 作为 `mm-sim` 的独立离线二进制构建，部署工具不再由 `exchange-connectors` 包承载该目标。两个覆盖训练导出与录制分析的集成测试源码随所有者迁入 `mm-sim/tests`，本轮未执行测试。
- `mm-core/offline-model-tools` 将 observed-training、参数拟合、有限状态参考求解、全局 QVI 求解、ReleaseBuild 编译/重建及研究 job 放在离线构建特性下。生产 `exchange-connectors` 依赖 Core 时关闭 Core 默认特性，仅由离线 `offline-tools` 显式启用；`mm-sim` 启用离线数学/编译能力并关闭 live order transport。静态 `cargo tree` 与分目标 `cargo check` 已核对这两个依赖图；未运行测试。
- `wal-verify` / `wal-checkpoint` 已从 live CLI 移入 `exchange-offline`，报告工具和 CLI 用例同步；Binance census 移除无效单值 venue/source 参数，systemd 入口收为单一 `mm-census.service`。
- 仅用于 adapter 边界/fault conformance 的 synthetic stream adapter 已从生产 connector 模块移到 integration-test support；默认 registry 只注册 Binance。
- GitHub `main` 的 `0839729` 曾记录 `cargo fmt --all -- --check`、`cargo check --locked --workspace --all-features`、`cargo clippy --locked --workspace --all-targets --all-features -- -D warnings`、`RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps --all-features`、`cargo build --locked --release --workspace --all-features` 和 `cargo +1.94.0 check --locked --workspace --all-features` 通过；新增的 `adapter_boundary`、`connectors`、`mm-sim --tests --all-features` 目标也通过 `cargo check` 编译，未执行测试。该记录不代表其后的本地提交已通过这些门禁。针对本地 `66c3f55` 的 replay 私有恢复 watermark 修复、`c3a547b` 的 Binance USDC 结算币绑定校验、`a5e26ed`/`54512bf` 的 watchdog emergency WAL 恢复与单次 Restart 修正、`1ec9e0f` 对模拟私有序号/账户事实版本/健康截止时间溢出的显式拒绝，以及 `6fe7968` 将 replay 报告补充为 gate bound 已知/未知计数与已知 epsilon 范围，执行了 `cargo check --workspace --all-features --bins`、`cargo fmt --all -- --check` 和 `git diff --check`；均通过。未运行测试、clippy、rustdoc、release build、MSRV 或 audit。`cargo audit --no-fetch --no-yanked` 的历史记录基于本地 advisory DB `4ef2df8e`（2026-11-13），未检查 yanked 状态；默认 audit 更新数据库曾因 `~/.cargo` 锁文件只读而失败。以上静态门禁不代表运行时、实盘、经济或目标主机验收。
- GitHub Actions 的自动 push run [#98](https://github.com/highfreqymjz/binance-usdc-mm/actions/runs/43581216937) 在 `91c4d67` 上执行了离线工具测试：市场 census 的 22 项通过，deploy 的 25 项中 2 项失败。失败分别是 census systemd 参数断言未包含现有的 `--symbols ${CENSUS_SYMBOLS}`，以及 mkconfig 的“不得覆盖现存配置”用例使用了未列出 BTCUSDC 的 BLZUSDT 样本。后续自动 run [#99](https://github.com/highfreqymjz/binance-usdc-mm/actions/runs/43581733904) 已结束且失败，指向 `96539de`；日志显示相同两项 deploy 失败、census 22 项通过，Rust format/clippy job 通过而 Regression job 被取消。两项 fixture/assertion 修正存在于本地 `8b1801a`，但失败 SHA 不包含该提交，修正尚无 CI 验证。本工作按用户要求未重跑测试；不得将修正记录为已验证通过。
- 后续主干修复 `344ea04` 收紧生成市场配置：拒绝超出 `i64` 的层数和无法表示的盘口端点，逐档 bid/ask 价格使用 checked arithmetic；生成器在分配 L3 盘口前核验配置种子深度的保守字节预算（warmup 可能修剪档位，因此不代表最终快照大小）。`cargo check --locked --workspace --all-features` 通过；未运行测试。
- `recording::generate` 不再复制未消费的初始 L3 venue 和事件带；`maximum_bytes` 现在限制实际产生的 Binance public/market 记录，不把不可消费的临时事件带算作输出。
- 本次静态审查发现并修复 `mm-sim::production_replay` 中虚拟时钟推进、安全退出期限、私有 keepalive 截止比较及 Core 命令 ID 生成的边界问题：危险加法现在使用 checked arithmetic，无法表示的虚拟时间/ID 显式失败，keepalive 比较使用饱和截止值。仅执行 `cargo fmt --all -- --check` 和 `cargo check --workspace --all-features --bins`，两者通过；未运行测试。该修复不构成时钟/ID 边界运行验收。
- 录制接线审计修复 receive-time 单调戳、连接切换/断连/快照/gap 传播和聚合成交 ID 邻接的溢出边界；生成市场 Binance wall timestamp 溢出时显式失败，不再饱和成相同的最大时间。`cargo fmt --all -- --check`、`cargo check --workspace --all-features --bins`、`git diff --check` 通过；未运行测试。
- 生成市场帧由本地控制的 generator 创建，`production_replay::feed_generated_stream` 不再把 Session 解码/应用拒绝记入报告后继续；拒绝现在使整次生成回放失败。录制的外部历史帧仍按逐帧拒绝统计。编译和格式检查通过，未运行测试。
- 录制读取器在时间戳检查成功后才移除 held frame 或提交连接/快照/成交 gap 状态；时间戳溢出错误不会先丢掉当前帧。编译、格式和 diff 检查通过，未运行测试。
- `mm-sim::L3Execution` 的 maker/taker/rejected-post 计数和强制平仓仓位绝对值改用 checked arithmetic；无法表示时整次回放失败，不再溢出或 panic。只做格式、主机编译和 diff 检查，未运行测试。
- L2 录制 venue 的成交量、成交数、拒绝数及挂单成交数量累计也改用 checked arithmetic；队列前置量扣减改为饱和减法，避免非法极值溢出。L3 Reduce 仓位绝对值同样改为 checked 运算。未运行测试。
- `production_replay::Tracker` 的起始截止、分块/小时推进和持仓驻留时间使用 checked arithmetic；输入时间倒退、时长乘法或 deadline 溢出都会使回放失败。未运行测试。
- 生产回放的调度/决策/逐类报告计数、生成输入记录数、基线仓位与订单 ID 改为 checked arithmetic；mark wealth 差值及驻留时间汇总也显式检查溢出。未运行测试。
- 模拟会计的费率范围、合约 tick/lot、出场仓位与 notional/fee 累计、成交 ID/数量/费用、funding 与净财富运算均增加输入域或溢出检查；深度外推偏移也改为返回显式错误。仅格式、bin 编译、diff 检查，未运行测试。
- 生成 L3 venue 的事件输入、订单 ID、队列/深度累计、closed-world 截断、事件与诊断计数均检查合法范围或溢出；引用价/标记价变动在推进时钟和修改状态前先验证。venue 聚合诊断溢出向上返回错误。未运行测试。
- baseline/reference path 的 session end、调度序号与定时推进、drawdown 差值/点数、成交 PnL/库存积分/市场统计、财富分解和 operating cost rounding 现在检查溢出，相关无效结果显式报错。仅格式、bin 编译和 diff 检查，未运行测试。
- L3 Reduce 限价现在按生产 Adapter 的 `LIMIT + IOC` 执行：只吃限价内的对手深度，未成交余量立即过期，不再错误挂入 L3 簿。IOC 成交帧按最后一笔成交发布 `EXPIRED`，前序仍是 `PARTIALLY_FILLED`；私有帧保留 LIMIT/MARKET、TIF、委托价（市场单为 0）、maker/taker、Reduce-only 与 IOC/市价残量 expiry reason。查询与即时 receipt 的终态一致。没有可减仓位时返回明确的 `-2024`，而非伪造一个成功但未成交订单；Core 会对该拒绝撤销 position confirmation 并要求恢复。L3 成交序号耗尽改为显式回放错误。当前生成回放以空仓启动，Core 对同时未决的 Reduce 总量做聚合预留；已有外部 Reduce-only 挂单导致的 `-2022` 场景尚不在模拟输入范围内。仅格式、workspace all-features bins 编译及 diff 检查通过；未运行测试。
- `ORDER_TRADE_UPDATE` 的精确 CANCELED 旧单事实现在可关联到唯一在途 Amend：仅当客户端/交易所身份、原价/原量、累计成交、代际和命令目标均满足前置版本证明时，Core 才在一个终态拒绝 receipt 中解除 Amend 并关闭旧单；不完整成交证据仍保留 UNKNOWN。L3 对 GTX 改单拒绝会先交付错误响应，再通过生产私有 decoder 交付对应取消帧，模拟真实“改单拒绝但旧单被取消”的副作用。仅格式、workspace all-features bins 编译及 diff 检查通过；未运行测试。
- 生成 L3 回放结束前，现在以 Core 已接收且 tick 对齐的 official mark，同时计算 Core `risk_wealth` 与独立虚拟账户财富；标记缺失/错位或金额不一致均 fail closed。成功报告 machine-readable 记录 mark 和两侧精确原子金额；账户 reconciliation 原有现金/仓位检查仍保留。仅格式、workspace all-features bins 编译及 diff 检查通过；未运行测试。
- QVI 风险准入的配对误差 `B_V + B_W` 现在要求当前状态同时落在生产价值和无新增风险受限价值的截断证书覆盖范围内，且误差和有限；否则 epsilon 未知、该状态不准新增风险。离线 gated solve 的组合 bound 溢出也作为未知处理。避免仅凭两个已知标量误差、忽略受限价值自身的状态覆盖条件而接受新风险。格式、workspace all-features bins 编译及 diff 检查通过；未运行测试。
- QVI gated continuation `Û` 只有自身误差总量已知且状态截断证书覆盖当前状态时，才能用于风险策略排序；否则回退到 `W`，该状态不新增风险。`Û` 的模型/网格身份仍先行核验，避免因证书未知而掩盖制品不匹配。
- 真实异步订单 worker 创建失败时，`spawn` 错误证明 socket 闭包未启动；Connector 现在先向 Core WAL 写入明确 `not-sent` 拒绝，再报告基础设施故障，不再把确定未发送的命令伪装成 `UNKNOWN`。
- 异步订单发送与撤销共用单个原子状态，`permitted → started` 和 `permitted → revoked` 只有一个胜者；revalidation 仅在确实赢得撤销转换时报告 `not-sent`，避免消费 permit 后、设置旧 `started` 标志前的竞态误报。仅做全功能和无默认功能 bins 编译及 diff 检查；未运行测试，发送/事实并发故障验收仍开放。
- 恢复已有 Core WAL 前通过 `Engine::inspect_state` 只读验证持久化合同和 adapter 部署身份，然后才进入可能修复尾部、清理 checkpoint 临时文件或追加 Restart 的恢复路径；它复用 Core `Replay` 和 checkpoint verifier。仅编译和源码顺序检查，不代表并发多进程恢复验收；测试未运行。
- `Frame::validate` 现在要求规范化市场事实（mark/reference、trade、ticker、snapshot、delta）的本地接收时间与承载帧一致，避免事实内部时间晚于帧却在 `EvidenceApplied` 末尾把 Core 逻辑时钟回拨。该规则不约束交易所时间或账户交易事实；仅静态检查、bin 编译与 diff 检查，未运行测试。
- 只读检查 GitHub Actions `43615641185`（SHA `0ede864`）：format 通过；Python 离线测试 22/22 通过，deploy 测试 23/25，两个失败分别是 installer stand-in 缺少新归属 `mm-sim` 的 `account-economics` 可执行文件、BTCUSDC 替换用例误传 USDT 文档 fixture；本地已修正对应 fixture 调用，但未运行测试。Clippy 唯一错误是 terminal Amend receipt 的可折叠嵌套 `if`，当前工作区有等价合并修正；本地只跑过 bins 编译，Clippy 未运行。Regression 与 advisory jobs 分别跳过，不能据此声称主干 CI 全通过。
- `production_replay::service` 的 32 项即时 work 上限耗尽现在作为失败返回，不再把可能的调度循环/未完成周期报告为成功。编译、格式和 diff 检查通过，未运行测试。
- 录制 L2 回放的平仓结算现在由 `recorded::liquidation` 在可见深度完整覆盖时返回现金；深度不足返回 `None`，不再按最后可见价外推；仓位绝对值和现金累加均使用 checked arithmetic，非法 tick/lot 与超域 taker fee 显式失败。生产回放在未解析时保留 mark-to-market 报告、将净结算和 close-adjusted 配对统计留空；只有两侧均完整平仓才发布配对结算统计。代码量快照见 `RUNTIME_BOUNDARIES.md`。仅做格式、主机编译与差异检查，未运行测试。
- 同一 service 中 Core work 规划、持久命令准入、账户健康刷新和 deadman 请求失败现在传播为 replay 失败，不再只记拒绝计数后返回成功；这些属于内部调度/安全合同错误，不能与市场中的正常风险拒绝混为一谈。格式、bin 编译和 diff 检查通过，未运行测试。
- 观测桥的 own-queue 内容不再把 `Pending::Place` 的未发送委托或 Amend 的保守价格包络当成交易所活跃队列。已发送/未知的下单、撤单、改单会显式签成 `qb=unknown`/`qa=unknown`，与“无自有队列”分开；等待/准备中的挂单不计作现有队列，等待/准备中的改单使用已确认旧价。训练导出与在线会话共用该签名函数，因此未知状态不会伪造精确队列标签，且未发布的签名会按现有机制 fail closed。仅格式、workspace all-features bins 编译及 diff 检查通过；未运行测试。
- 私有订单回报的观测内容现在在 Core 应用 receipt 前捕获，因而使用回报到达前的订单/队列状态；查询确认、直接响应与 `Session::step` 共享该顺序。无 HTTP 响应不再伪装为 `receipt` 批次，而以无消息观测推进后验。全功能与禁用 live-order transport 的 bin 编译、格式及 diff 检查通过；未运行测试。
- Binance 私有 user-stream frame 的 observation kind 现在包含其规范事件源（如 `private/ACCOUNT_UPDATE`、`private/ORDER_TRADE_UPDATE`）及同批 Core facts；空 facts 的账户/订单事件不再共用空签名。线上模型与 ObservationTap 共用此批次内容，未发布事件类型仍会被 release label 白名单拒绝。
- 私有解码得到的账户/订单变更先持久化 `account_refresh_required`，MARGIN_CALL、账户模式变更、listen-key 过期及外部算法/策略/网格事件也先写入各自 trip，再提交会触发模型推进的 canonical frame，消除了 stale health 下的准入窗口并保证崩溃时 fail-closed。ORDER_TRADE_UPDATE 的改单副作用 receipt 仍在事实帧后关联；无效帧由 `private_at` 追加 `private_evidence_invalid` trip。两种 transport feature bin 编译、格式及 diff 检查通过；未运行测试。
- 录制 L2 的 mark 不可用区间现在保留为 JSON `null`，不再填 0；最终双边 mid 缺失时 `net_before_close_usdc` 与相对 mark 的 `close_usdc` 为未知，能够独立算出的现金加可见平仓仍可给 `net_usdc`。配对 marked 值/区间和净收益置信区间只在所需区间完整时发布，并记录未知 mark block 数。仅格式、workspace all-features bins 编译及 diff 检查通过；未运行测试。
- 录制 L2 深度不足以完全平仓时，回放不再用最后可见价给缺失深度外推终值：`net_usdc` 与 `close_usdc` 输出未解决（JSON `null`），mark-to-market 结果仍保留；配对报告分开保留 marked 对比，仅双方终值都完整解析时才输出 resolved 净收益/置信区间。生成 L3 回放本就因无法平仓而失败。格式、bin 编译和 diff 检查通过；未运行测试。
- 静态检查不代表模型校准、联合转移误差、隐藏队列、真实账户闭环或目标主机部署已验收。

## 收敛状态

目标仍是三个 crate：`exchange-connectors`、`mm-core`、`mm-sim`。Core 持有生产决策和账务，connector 持有 Binance 协议/网络/Session；`mm-sim` 持有虚拟执行真值、生产内核闭环及离线实验/训练/校准编排。历史材料不得进入活动运行、构建或通用测试依赖；设计能力缺口仍按上表逐项标记，不能因入口已收拢而视作完成。

模型入口收拢记录：CLI 拟合入口为通用 `calibrate-release`，唯一发布链为 `ReleaseBuild` → `build-release` → `ModelRelease`。旧 quote-edge 拟合入口与回放 ReleaseDecider 已移除。测试构造器集中在 `mm-core/tests/support/release_fixture.rs`，只用于 connector/simulator 测试合成 release，不是拟合器或生产发布模板。标准完整 QR-Hawkes/联合 Bayesian/联合财富与多订单候选仍未接通；入口唯一不代表目标完整模型已接通。

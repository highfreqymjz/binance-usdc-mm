# 统一项目验证记录

> 本文件只保存有日期的历史检查记录，不是当前能力、运行手册或任务清单。旧命令、路径、分支、测试数量只描述当次对象，可能已不存在，不应直接执行。当前规范见 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)，当前状态见 [IMPLEMENTATION_STATUS.md](IMPLEMENTATION_STATUS.md)，当前任务见 [AGENT_COORDINATION.md](AGENT_COORDINATION.md)。


旧迁移记录不作为任何现行交易所的验收；不依赖仓库外临时路径或已经删除的工作树作为证据入口。

## 2026-11-07：初始实现

新增测试覆盖快照桥接等号、重复与缺口锁存、消息原子性、连接 epoch、未知改单互斥敞口、取消未知预留、成交 ID 去重、CTMC 解析解与误差预算、Hawkes 衰减与稳定性条件、动态整数尺寸和非凹搜索、精确小数及 HTTP UNKNOWN 分类。

整个交易系统仍未完成；这些测试不涉及账户、真实资金或盈利验证。

迁移后 cargo test --offline --workspace 全部通过：10 项合同/数值测试。独立 replay CLI 成功应用快照桥接增量，last_update_id=11，best_bid=[99,12]、best_ask=[101,10]。Cargo.toml、Cargo.lock 和活动 crates 已检查无 engine-core、kraken-protocol、trading-app 依赖。测试仅用合成数据。

## 2026-11-07：持久状态与账务闭环

新增经济等价账本、数量/费用分阶段去重、精确资金事件、带版本及 SHA-256 链的 WAL、独占文件锁、发送尝试持久化、未决重建、规则版本拒绝、风险委托校验、加权 ES、保证金分段算子、条件队列过滤、共同似然变点过滤、普通私有执行解码与基础 LIMIT 过滤器。

累计 25 项测试。新增用例覆盖日志截断/篡改、i128 往返、不可覆盖已有日志、迟到费用、恢复保留 UnknownPlace、重复发送拒绝、超预算改单原子回滚、旧规则拒绝、概率尾部、排队服务量不足、条件成交证据和极小似然。测试中发现并修复内部标记枚举的 i128 反序列化问题，以及有符号服务量差产生负成交的问题。

实际 scenario/recover CLI 在合成数据上结果一致：position=20，cash_product_atoms=997997，原订单 total=50、filled=20、pending=UnknownCancel。无网络、无真实账户。尚未验证生产联合模型、真实钱包/保证金、线上恢复或盈利。

## 2026-11-07：私有事实合并与有限盘口覆盖

完整 `cargo test --offline --workspace` 39 项通过，包含本机 TLS/WebSocket 测试；`cargo clippy --offline --workspace --all-targets -- -D warnings` 通过。原始结果见 `tests/legacy-regression/validation/private-tests.log`。

新增覆盖：乱序累计缺口补齐；撤单期间成交不解除撤单；缺费用不阻塞撤单；账户部分更新不清零仓位或重复增加现金；原始私有故障与孤儿订单经 WAL 恢复仍存在；有限盘口覆盖退化；交叉更新两侧原子拒绝。私有 CLI 合成回放与 recover 输出状态逐字段相等，仓位 20，现金 997999，保留孤儿订单问题。没有连接真实私有账户或发送交易命令。

协议复核来源：[Binance User Data Streams](https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/user-data-streams)。ACCOUNT_UPDATE 为变化项证据；跨消息类型不假设统一全序。现阶段这部分只实现保守合并与恢复锁存，没有声称完成真实账户一致性认证。

## 2026-11-08：CI 与依赖安全公告

新增 `.github/workflows/ci.yml`：fmt 与 clippy（`-D warnings`）、stable 与声明 MSRV 1.94.0 两套完整测试、`cargo doc -D warnings`、release 构建、README CLI 离线冒烟（`scripts/smoke.sh`），以及每周定时的 `cargo audit`。第三方 action 固定到完整 commit SHA，由 Dependabot 提出更新。

`cargo audit` 在 main（6df3562）上报出 6 个漏洞和 1 个 unsound 警告：rustls 0.23.40（RUSTSEC-2026-0285、-0346、-0348、-0349）、rustls-webpki 0.103.13（RUSTSEC-2026-0382）、webpki-roots 1.0.7（RUSTSEC-2026-0381），以及 anyhow 1.0.102（RUSTSEC-2026-0190，unsound）。只更新了 Cargo.lock：rustls 0.23.46、rustls-webpki 0.103.16、webpki-roots 1.0.11、anyhow 1.0.104，全部兼容 MSRV 1.94。

本地结果（macOS arm64，rustc 1.99.1 与 1.94.0）：fmt、clippy、stable 58 项测试、1.94.0 58 项测试、文档构建、release 构建、CLI 冒烟、`cargo audit` 均通过。GitHub Actions 在本分支的结果见 PR。只验证了工程检查，不涉及账户、网络交易或盈利。

## 2026-11-08：运行时事件处理复杂度

问题：`State::apply` 为保证全有或全无，每个事件复制整个状态；`DurableEngine::apply` 再复制一次，`PrivateFrame` 复制第三次。同时容量计数、`check_exposure`、`missing_fees` 和 `Evidence::bind` 都会扫描全部历史。已结束订单从不清理，所以每个事件的成本随运行时间线性增长。

测量方法：release 构建，Apple M5 Max、48 GB、macOS 27.3、rustc 1.99.1。先构建 N 张已结束订单的历史，再计时 300（修复前）或 1,000（修复后）个“下单→发送→终态观察”循环，取每个事件的平均耗时。修复前每事件平均：0 张历史时 10.7 µs，1k 时 76.2 µs，5k 时 353 µs，10k 时 806 µs，20k 时 1,566 µs。修复后：1k 时 1.86 µs，20k 时 2.40 µs，100k 时 3.19 µs。复现命令：`cargo test --release -p binance-mm --test state_scaling -- --ignored --nocapture`。

修复：用持久化映射（imbl）保存状态，复制成本为 O(1)；未结束订单索引、缺费计数与 client→order 反向索引替代全量扫描；派生索引不写入序列化结果，反序列化时从主数据重建。

验证：workspace 60 项测试通过，其中新增 `derived_indexes_match_full_scan_and_rebuild`（40 个随机种子、每个 400 步）与 `terminal_orders_leave_capacity_and_exposure`。README 的 `scenario`、`recover`、`replay-private`（及其 `recover`）、`replay` 输出与 main 逐字节相同，生成的 WAL 也逐字节相同。已结束订单的保留策略和每事件 fsync 仍未处理。只验证了离线合成数据，不涉及账户、网络交易或盈利。

## 2026-11-08: CTMC reward error contract and collaboration

Added a separate absolute reward-unit truncation bound using the Poisson tail first moment, plus positive/negative high-reward analytic regression and rejection of nonfinite reward rates. Probability error, reward error and unsupported mass remain separate. The shared workspace tests passed before isolation; validation of the isolated branch is recorded below. No live-account or economic acceptance is claimed.

Isolated worktree /private/tmp/binance-codex-collaboration (origin/main 6df3562 plus this PR): cargo fmt --all -- --check, cargo clippy --locked --workspace --all-targets -- -D warnings, and cargo test --locked --workspace all passed. Total 59 tests, including 20 joint-model tests and the local TLS/WebSocket test. Other contributors' uncommitted inference/artifact changes are excluded from this result.

## 2026-11-08: Conditional cancellation kernel

Added six independent checks: finite-bin/offset/geometric-tail normalization and sampled frequencies; impossible physical removals and own-liquidity protection; shared likelihood/sampler normalizer; missing-context rejection versus zero-event exposure; very small supported tail mass; and state-dependent CTMC against the analytic 2->1->0 cancellation chain. The CTMC test also verifies omitted mark mass is retained as unsupported intensity. These tests use synthetic states, not exchange execution or profitability data.

Validation on isolated branch codex/conditional-cancellation-marks: cargo fmt --all -- --check, cargo clippy --locked --workspace --all-targets -- -D warnings and cargo test --locked --workspace all passed. Total 65 tests including 26 joint-model tests and local TLS/WebSocket. No live account was connected.

## 2026-11-08：模型输入合同补强

本次修改 inference/artifact：拒绝同一批次重复 depth/trade/private 聚合键、非有限交付特征和撤单参数；制品拒绝重复特征名称，支持域检查先验证制品哈希并拒绝空后验、非有限参考价，价差采用 checked_sub。新增两项回归测试验证重复证据失败时后验不变，以及非有限撤单参数不能进入模型。

`cargo fmt --all -- --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings` 通过。`cargo test --locked --workspace -- --skip native_tls_websocket_routes_and_pongs` 共 60 项通过（其中 joint_model 22 项）。首次完整测试在网络测试绑定回环端口时被沙箱以 Operation not permitted 拒绝；网络测试本次未通过验收。

这是模型合同修复，不表示规范 B4/B5 完整验收。现有联合核的逐条规范覆盖、生产观测适配、时间外校准、规模支持和经济证据仍须核验；没有生成真实校准结果或声称实盘能力。开始时工作区已有 CTMC、联合模型测试及协作文档改动，本次保留这些改动。

## 2026-11-08：可继续写入的持久恢复

新增 Journal::resume：先以独占文件锁 fencing，再用同一文件描述符完整验证 schema、长度、序号、校验和和哈希链；保留 EOF 游标、下一序号和链尾哈希，继续写入原日志。残缺/篡改日志拒绝恢复且不修改原始证据。

新增 DurableEngine::resume 和持久 RecoveryStarted 事件：重启后的已尝试命令转 UNKNOWN，写恢复锁存后才返回可写 engine；锁存阻止新增风险，保留取消能力。新增 resume CLI，按 max_record_bytes 有界读取离线恢复事件。只读 recover 行为保留。尚无真实 REST 对账证据解除 recovery_required 的路径，因此该入口不能恢复实盘报价。

新增三项测试：竞争执行者无法同时恢复；哈希链续接与 UnknownCancel 二次恢复；残缺尾部不被覆盖；CLI 测试独立重读日志验证现金事实和锁存。durable 共 23 项通过；此前其余离线 40 项通过。网络测试取得回环监听权限后单独运行通过，消除了前轮环境阻塞；这些测试不访问交易所、不发送订单。fmt 与 all-target clippy 通过，最终测试新增后再次执行。

## 2026-11-08：持久命令代际及结果合同

对应规范 19.1–19.3。修改 runtime.rs、orders.rs、tests/durable.rs：每轮命令持久代际与结果记录，确认/明确拒绝的区别，重复结果去重及冲突拒绝，旧 ACK 不覆盖新命令。Live 非终态快照不会解除 pending/UNKNOWN 撤改，数量变化需命令关联证据；终态和累计成交仍要求逐笔记录一致。命令结果经 DurableEngine.apply 的 WAL 同步后才提交内存状态。旧日志通过事件重放重建代际；含非终态管理快照的旧日志采用更保守语义，可能保持未决或拒绝后续矛盾事件，不自动修复日志。

六项新增回归覆盖：旧代际 ACK 与撤单拒绝、发送尝试前回报与重复冲突、UNKNOWN 改单跨重启与成交补齐、部分成交后拒单冲突与撤单终态、改单拒绝后保留真实成交、改单导致原数量订单取消。使用合成证据；没有连接交易所或发送订单。

完整 workspace 68 项测试（前四项新增）通过，含本机 TLS/WebSocket；最后两项新增后 durable 29 项通过，总覆盖计 70 项。fmt、all-target clippy 和 diff 检查通过。编译工具链 rustc 1.98；声明 MSRV 1.94，本机没有安装 1.94，本轮未验证最低版本。真实响应分类、请求 ID/modifyId 关联、账户恢复证据和生产发送路径仍待实现，不能称为整个执行安全系统已完成。

## 2026-11-08：执行安全基础首批故障注入

新增 safety.rs、tests/execution_safety.rs，修改 runtime/journal/lib。策略之外的健康/deadman/风险预留与应急状态机已接通持久事件。通过真实 append 写入路径逐字节注入短写、disk-full 和 fsync 失败；runtime 验证 fsync 失败不会返回发送授权或提交内存状态，后续写入 poisoned。发送 WAL 每个截断位置拒绝恢复且保留原证据；完整发送恢复 UNKNOWN。九项集成测试覆盖八类健康故障、时钟/过期、deadman、预算跨重启、应急部分退出/崩溃/不明方向、L2 缺口、账本溢出和迟到费用。

`cargo test --locked --workspace` 共 81 项通过（包括本机回环 TLS/WebSocket），fmt、all-target clippy、diff 检查通过。独立端到端网络执行与真实账户核验尚未完成；精确范围、剩余工作和官方协议来源见 EXECUTION_SAFETY_ACCEPTANCE.md。

## 2026-11-08：v2.1 研究与交付设计复核（仅文档）

阅读用户附件、完整设计与实施/协作记录，并检查 main、public_facts、joint 的训练、控制和 MPC 接口。用户确认历史主要障碍是执行/数据/工程未贯通。新增设计第 28–34 节，修订模型的首版依赖、直接联合结果预测、边际成交单位价值、固定继续策略评价、证据合同和 D0–D4 交付顺序；同步 IMPLEMENTATION_STATUS 与 COLLABORATION。既有代码和此前未提交修改保留。

核对原始论文与官方说明，来源及阅读限制记录于设计第 34 节。没有取得过去两年订单数据，也没有校准真实收益模型。远端 fetch 因 DNS 不可达失败，GitHub 连接器搜索返回仓库不可访问；本次不是远端全部 PR/issue 的完成度审查，没有推送或发布。

验证：章节编号 0–34 连续、S/R 引用全部有定义；用 Decimal 复算单/双 lot 反例（+0.2/-0.1 USDC）和 0.2 bps 收益覆盖 1 USDC/日成本所需 50,000 日成交额；`git diff --check` 通过。仅文档改动，没有新增或重跑 Rust 测试，不引用旧 81 项测试作为本轮执行证据。没有连接账户、发送订单或声明系统已完成/盈利。

## 2026-11-08：工程底座方案审查及公共事实层

当次独立方案说明现已删除，现行合同已整合进最终设计；当时的改动为：保留事实/推断分离并补齐容量、单位、Mark T、重复语义、归档及安全实施顺序。新增 binance-protocol/market.rs、public_facts.rs、archive.rs 和 tests/public_truth.rs；修改 Book、capture、Journal、Recorder、CLI 和显式容量示例。

新增 8 项测试实际通过：独立字段精度和资金费时间；q/nq/缺失/重复/冲突/缓存淘汰；未知区间不被零星价位桥接；24 种公共/私有交付交错；30 种快照缓冲切点与序列丢失；schema 2 原始与标准化/快照提交/时间/封口及重复回放；Book 与队列容量失效及异常退出 join；活动写者归档拒绝、真实 Zstd 压缩/解压双哈希、manifest 修改与归档篡改拒绝。

`cargo test --locked --workspace` 共 89 项通过，含本机回环 TLS/WebSocket。fmt、all-target clippy（deny warnings）、diff 检查通过。Zstd CLI 为本机 1.5.7；归档测试需要安装该程序。新增代码未添加 Rust 依赖。使用 rustc 1.98，未复验声明的 MSRV 1.94。全部新行情/私有 fixtures 是合成数据；未访问真实账户、上传 S3 或发送交易，不将这些结果解释为联网生产验收、长期稳定性或 P99 性能证据。

内存口径：Recorder 限制排队序列化字节，不声称等于进程 RSS；示例 64 MiB writer/32 MiB bootstrap/4096 dedup/100000 Book 价位是明确的待测工程容量，不是已验证硬件能力。capture/replay 封口时计算整簿 hash，不在每个事件上做整簿序列化。

## 2026-11-08: shared request budgets and Fable handoff

Isolated branch codex/shared-request-budget based on foundation 51ba73f / PR #12. New request_budget.rs, eleven independent tests and integration contract. Covers shared IP/account/connection dimensions, fixed windows with uncertain server time, atomic reservations, retained attempted/UNKNOWN/rejected debits, additional recovery-plan headroom, rule/serial/time-domain rechecks, cooldown, counter reconciliation, restart gating and terminal-identity retirement. The finite two-request reference enumerates 4,800 combinations, including attempted/unknown first requests. Late serials cannot target reused names after safe retirement.

`cargo test --locked --workspace`: 100 passed, including local TLS/WebSocket and actual Zstd tests. fmt, all-target clippy with warnings denied and diff checks passed. Rustc 1.98; MSRV1.94 not locally verified. No Rust dependency changes, venue quota constants, account connection, live send or cloud upload. Unknown response-counter overlap is retained conservatively and may bind request capacity; this is explicitly reported rather than guessed away. #14 still needs actual capability costs, timing/header evidence and atomic WAL/send integration.

Published Fable-available child issues #13-#16 and own claim #17; parent #5/#8 have coordination comments. New issues are available tasks, not proof of Fable acceptance. Pending PR/main capabilities remain separate.

## 2026-11-08: reviewed integration candidate

Combined PR #3/#4/#10/#11/#12/#18 on an isolated worktree, preserving both structural-sharing/active-index performance changes and all safety/command-generation fields. Added four independent integration regressions and fixed corrupt-budget restoration plus zero-jump CTMC reward overflow. Explicit Zstd installation added to CI.

Local candidate checks: 112 workspace tests passed (one manual performance test ignored in normal run); manual release complexity test passed separately; fmt, all-target clippy, docs with warnings denied, release build, CLI smoke and diff checks passed. GitHub stable/MSRV/audit checks are still required on the published candidate. The obsolete standalone integration report was removed during the 2026-11-10 documentation consolidation; this dated summary retains its validation scope. This does not validate account execution or production operation.

## 2026-11-08：模型层离线闭环及一致性补强

本地基准 51ba73f，新分支 codex/complete-model-layer。保留开始时已有的四份文档修改；本轮代码改动仅 joint 目录、模型测试和合成示例。未修改协议、采集、账本、WAL、网络、安全执行或部署实现。远端 fetch 因 DNS 失败；GitHub 连接器 PR/issue 搜索无仓库访问权限，没有推送、发布、评论或声称已完成独立审核。

实现范围及明确边界见 IMPLEMENTATION_STATUS.md。新增直接多状态联合结果模型、完整 episode 标签与删失、时间隔离结构选择/最终评价、时间块 bootstrap、固定继续策略配对一步改善、有限支持与合法数量统计、只读事实/队列桥、参考换算、经济窗口/校准，以及自适应数值研究。结构核修复撤单数量裁剪/不存在价位 self-event，统一条件 law 的采样/增强路径似然/CTMC；后验校验参数 hash、维度、权重、历史/暖机/checkpoint；累计成交保留 bootstrap offset 并跨改单代际；ACK 终态/代际单调；顺序替换可复用因果订单槽但不消除两次成交的库存风险；MPC 使用同模型内配对差后再取稳健下界。

新增 25 项测试：joint_model 从 22 增至 32，model_completion 15 项。包括可手算的条件撤单似然与纯死亡 CTMC、撤单零支持、损坏后验/RNG 原子性、同动作配对误差为零、共享队列发布假设、720 种 ACK 交付排列、累计成交跨代际、顺序/重叠替换、直接多状态完整轨迹、第二 lot 的 -0.3 USDC 边际反例、策略/未来信息/未解决标签拒绝、时间最终留出、支持外数量、稳健排序翻转、账户窗口费用不双扣、普通 nq 去重、参考因果性、时间块集合、Brier 零质量键，以及真实 CLI 的 create-only 输出。自适应 H 的 pilot/final seed 隔离与管理时刻固定作为既有 MPC 测试的新增断言。

最终执行：cargo fmt --all -- --check；cargo clippy --locked --workspace --all-targets -- -D warnings；cargo test --locked --workspace 全部通过，共 114 项测试，含本机 TLS/WebSocket 和归档。最初沙箱拒绝回环监听，申请该测试运行权限后完整通过。rustc 使用已安装 stable 1.98，声明 MSRV 1.94 本机未安装，本轮未验证最低版本；没有依赖变化。

端到端命令：cargo run --locked --bin joint-model -- --input examples/model-workflow.json --output /tmp/model-workflow-final.json --maximum-input-bytes 1000000。成功生成带哈希模型、模型选择结果、74 行最终时间留出评分（未支持行 0，两个最终时间块）、两项候选摘要及选择 1 lot 的 Proposal。示例 source_sha256 指向 examples/model-scenario.txt 的真实 SHA-256，数据种类明确 Synthetic；训练、结构选择、最终时间留出及决策时刻分开。结果文件为本地临时研究产物，未提交真实账户/原始采集数据。

没有真实市场或自有订单校准、盈利/容量/尾覆盖或实时性能结论。有限经验直接支持及结构模型启动前未决命令/未交付成交的初始联合分布仍须在对应声明域内接入并验证；研究风险约束不是生产安全核。B4/B5 和 D3/D4 不标记验收通过。

## 2026-11-08：联合模型/QVI 唯一设计与经济敏感性评估

用户授权评估收益、交易频率、风险及做市系统相关指标并更新唯一设计。整体重写 FINAL_SYSTEM_DESIGN.md 为 18 节，保留 Hawkes—队列—执行主模型、信念状态及 QVI/SMDP，补全财富、风险、观测、计算、KPI、情景、容量和 Q0–Q4 验收。将 FOUNDATION_REVIEW_AND_PLAN 的现行底座合同并入总设计并删除该独立设计；同步 README、实现/模型/协作/任务文件的当前指向，历史实施与测试证据保留。

数据边界：在本地项目中仅找到合成示例和历史验证记录；公共 BTCUSDC/ETHUSDC 24h 网页请求不可用。核对官方 Account/Trade/Market/Public 文档，没有取得本账户佣金、连续行情、真实执行、部署延迟和费用数据。所有收益/频率/风险数字是明确假设的算术敏感性，不是预测、统计置信区间或上线参数。

验证：运行标准库 Decimal 复算脚本 scripts/evaluate_design_scenarios.py；核对净收益矩阵、盈亏平衡、资本周转、频率/请求、费用混合、库存冲击和正态近似样本精度。检查 18 节结构、无工作文件冲突标记、Markdown 本地目标存在和情景表格与脚本一致；git diff --check 通过。对本轮前后 61 个 Rust/Cargo 文件计算 SHA-256，内容均未改变。本轮不运行/声称 Rust 测试，也不把此前测试结果视为新控制器验收。

仓库边界：开始时已有 unmerged index 和其他未提交修改；本轮未 git add/commit、未解决代码合并、未修改相邻 main 工作树、未发布/交易。文档工作完成不表示 main 已更新或仓库合并完成。

## 2026-11-08：六项成立性合同与有限数学反例

将用户附件六项审查意见融入 FINAL_SYSTEM_DESIGN 的既有章节，不另建设计版本。核对部分信息控制、状态依赖 Hawkes、价值等价论文和 Binance Account/Trade 官方文档；新增合同为本项目推导与验收要求，不声称文献已证明本系统盈利。

运行 python3 scripts/verify_qvi_contract_examples.py：用 Fraction 精确复核相同队列均值不同成交、不可读取隐藏奖励、相容模型动作翻转、估值基准不变性、首尾安全但中途越界，以及两状态/两动作/三决策有限动态规划误差界。最后例子的 δ=601/1000，2δ=601/500，实际策略损失为 9/50、7/80；证明适用条件见总设计 7.4，不外推真实控制器。脚本是反例/算术验算，不是完整六合同实现测试。

重新运行原经济情景脚本成功；本轮没有修改情景假设或声称取得真实收益。核对总设计 18 个主章节、本地链接及无冲突标记，git diff --check 通过；61 个 Rust/Cargo 文件与本轮开始时 SHA-256 一致。未运行 Rust 测试，未解决 pre-existing unmerged index，未暂存/提交/交易。真实状态充分性、动作响应识别、联合路径校准、压缩误差及生产策略证书仍待验收。

## 2026-11-08：物理时间可观测 SMDP 首项实现

新增 joint/smdp.rs，并接入现有 joint-model Job::SolveObservableSmdp，提供 examples/observable-smdp.json。实现有限信息状态 DAG 的物理时间终点、观测一致性、隐奖励积分、区间首次越界概率、后向最优值及共同策略评估。新增四项回归，覆盖隐藏路径泄漏、不同等待时间、首尾风险恢复、零时间环/概率缺失/终端未解决和不支持策略拒绝。该模块仅为 Q2 参考能力，尚非完整系统；当时的缺口说明已被现行实施状态取代。旧参考函数有回归调用，暂不以删除测试的方式清理。

验证：cargo fmt、严格 clippy、CLI 示例及完整 workspace 测试；回环网络测试经沙箱权限批准后通过。未部署或发交易指令。工作树既有 unmerged index 保留，不把构建通过视为 Git 合并完成。六项合同的真实数据与生产验收继续保持未完成。

## 2026-11-08：重复求解器清理与有限信念控制接通

删除 control::finite_bellman 及专用 Transition/FiniteAction/Bellman 类型；删除 adaptive horizon 请求/报告/求解与固定 reviews 包装、AdaptiveSolve CLI 分派。没有保留旧命令别名。原终端回归迁移到物理时间 SMDP 测试；保留独立插值回归。Hawkes、过滤、执行模型及固定策略 rollout 对比工具职责不同，未因名字类似而删除。

新增 observable 有限隐核编译：每个真实状态/动作 law 校验，通过实际观测分组计算后验；隐藏奖励/越界不进入后验；纳秒物理终点、状态/分支容量及下溢失败关闭。SolveFiniteBelief 经唯一 CLI 接入受约束 SMDP；新增有限例子。参考控制支持在会话开始随机选择完整策略，对一个会话路径风险上界约束穷举策略及两策略混合；容量超出不报告最优。最优范围是该有限策略混合类，不覆盖任意连续或约束策略。

修正上一增量中路径风险的标识与计算：隐藏路径相关时原递推不是精确概率，现输出 union 上界 path_hit_probability_upper_bound，不再假设越界与未来独立。风险界仍使用浮点，未签发严格数值风险证书。

验证：新增隐收益无信息/收到信号有信息、容量及核拒绝、删除命令拒绝、会话风险预算混合测试；CLI 有限信念示例返回 4 节点、2 策略、零风险上界/零期望价值，隐藏全知策略不能取得 1 USDC 的虚假优势。格式、严格 clippy 及 workspace 回归通过（原有 1 项忽略）。

系统尚未完成：真实 Hawkes/共享队列/执行/交付到有限核编译、一般风险增广、结构/统计/压缩误差证书、版本化 Proposal 到真实传输/恢复/应急的闭环及真实数据经济验收仍待实现。Git 已有 unmerged index 尚未处理；未提交、部署或发单。

## 2026-11-08：Hawkes/执行核到控制器接入

按用户明确范围新增 connected 场景树接入与 SolveConnected CLI：复用现有 rollout 的同一 Hawkes/队列/延迟执行路径，固定复核时刻截取 Delivered，隐奖励不参与节点选择，叶端使用完全解析的会话目标。跨决策命令 DAG 校验改为基于实际已提交 ID，保留未知依赖/重复拒绝。前缀重放保留在途竞态，不从盘口/库存快照重新启动模拟器。

新增五项测试：Funding/库存/费用/退出与原核一致（−4.396 USDC）；Post→依赖上一时刻 ACK 的 Cancel 跨复核生命周期；预算/seed 隔离/起始未决及非法时钟拒绝；活跃 Hawkes 留出观测支持外使整体收益为 null；Job 往返及 hash/期限拒绝。新增 examples/connected-hawkes.json；CLI 运行产生 3 节点、6 次 rollout、2 条有支持留出路径及零收益的合成结果。严格 clippy、格式及完整 workspace 测试通过（原有 1 项忽略）。

当前完成有限调度观测/已解析起始执行域的离线核接线，未完成设计中全部状态域：初始在途命令和隐藏账户库存增广、观测泛化/压缩、一般会话约束求解、统计/模型误差证书及真实生产接入仍未验收。存在 rejected 路径候选或留出观测无支持时 root_plan 拒绝输出；不将受限域称为整个系统完成。未发送订单、部署或处理既有 Git 合并。

## 2026-11-08: Joint execution bootstrap and explicit observation grid

Added ExecutionState/ExecutionEvent/PendingEvent and RolloutStart. Both connected search and held-out evaluation resume latent inventory/cash and in-flight command/delivery states through rollout_from, sharing the original engine. Validate common command/ACK facts, clocks, identities, resource counts, private account deltas and lifetime fills; pending effects generate their own ACK exactly once. Late notifications do not rebook pre-start fills.

Four new regressions cover hidden initial fills, pending effects, effective orders with pending ACK, and account-preserving observation buckets. examples/connected-pending.json produces one first observation branch, approximately -0.599 USDC objective and four supported holdout paths. Formatting, strict clippy and workspace regression passed (one existing ignored test).

This accepts a supplied joint posterior; it does not estimate arbitrary live execution posteriors or certify observation compression, unknown-delivery tails, liquidation physics or live authorization. No orders/deployment/commit; existing unmerged index retained.

## 2026-11-08: Durable request accounting and authenticated wire gate

Installed runtime-owned request capabilities/costs, counter reconciliation, protected contingency, cooldown and completed identity retirement as WAL events. BudgetedSendAttempt binds command generation, safety clock, inferred request purpose and capability costs; reservation/attempt debit and send flag commit in one state/WAL transaction. Legacy send events cannot bypass an installed managed budget. Restart retains uncertain debits and clears budget readiness. Definitive command evidence resolves accounting without refunding consumed capacity.

WirePrepared persists exact normalized method/path/parameters after symbol/rule/unit/price/quantity checks. Same-generation replacement is rejected. transport::dispatch invokes the sender only after durable admission, then checks authority through its bounded write delay; failures keep UNKNOWN and debit. Signed REST adapter supports One-way LIMIT GTX, cancellation and limit amendment; credentials/signatures never enter serialized state. Hosts are restricted, redirects disabled, each request uses a fresh agent, mutations have no explicit retry loop, responses are bounded and HTTP success does not confirm an order. 429/418 preserve response evidence and latch cooldown; missing retry timing remains blocked conservatively. MARKET reduce-only is explicitly unsupported pending a separate validated market-order capability.

Five new regressions inspect recoverable WAL inside the mock socket callback, assert a single request debit, no second send, UNKNOWN retention/restart gating, atomic rejection, post-WAL permission expiry, definitive response accounting/retirement and cancellation wire binding. Strict clippy and workspace regression were run. No real signed HTTP was invoked; authenticated venue fixtures/account mode/recovery/watchdog/controller scheduling remain incomplete. No credentials were read and no order was sent. This increment does not mark the system complete; current gaps are in IMPLEMENTATION_STATUS.md.

## 2026-11-08: architecture replacement and bounded search increment

Reviewed primary QR-Hawkes (1901.08938), Market Maker's Dilemma (2502.18625v2), and SD-Hawkes Order Placement (2610.37324v1). Replaced design sections 5-8 and migration requirements: observed-scale joint kernel, local joint execution belief, and bounded Bellman search. Removed full L3 reconstruction, BOCPD, model-promotion architecture, and full-dimensional grid requirements. Consolidated the former model-layer and backlog documents into IMPLEMENTATION_STATUS, then deleted the redundant files; retained historical evidence and safety acceptance.

Implemented CompiledTree::improve_policy in mm-core/joint/anytime.rs. It validates a feasible seed, reevaluates full-session risk, honors evaluation budgets and cooperative monotonic deadlines, and returns explicit stop reasons with unknown optimality gap. Six new tests cover enumeration agreement, excessive tail-loss rejection, budget/deadline retention, invalid risk evidence, policy-product overflow, and a local optimum trap. This is the first implementation increment: multi-node moves, incremental tree construction, observed-scale kernel estimation and runtime replacement remain incomplete. A single evaluation is not preemptible. Fixed the existing cross-crate Observation::validate visibility error to allow workspace compilation.

Validation:
- cargo test --offline -p mm-core --lib --quiet: 7 passed, including 6 new tests.
- cargo test --offline --workspace --quiet: 182 passed, 0 failed, 1 pre-existing ignored test; passed after escalation for the localhost TLS listener. Initial sandbox run was denied local socket binding; no tests were skipped to obtain a passing run.
- verify_architecture_decisions.py, verify_qvi_contract_examples.py and evaluate_design_scenarios.py: passed. Calculations are synthetic counterexamples, not market calibration, timing benchmarks or PnL forecasts.
- rustfmt check on the new anytime module: passed. Workspace fmt remains failing with pre-existing multi-file formatting differences (11394 output lines); user work was not mass-reformatted.
- Strict workspace/all-target clippy: failed with 11 existing warnings in belief_qvi/control/controller/execution_lift/engine/handoff and related code. Warnings were not suppressed.
- Declared MSRV is 1.94; only stable 1.98 is installed. MSRV not verified.
- Local Markdown targets in design/status/README: checked. Remote fetch and PR/issue reads failed DNS; remote state was not verified. No staging, commit, adjacent-main edits, credentials or orders.

## 2026-11-09: bounded joint controller integration

mm-core package tests passed. Extended the local-trap regression: full joint candidate evaluation obtains the enumerated optimum 3, while a one-evaluation budget returns feasible value 0 and unknown gap. Proposal carries explicit finite-domain search status. Runtime no longer computes the Cartesian policy product as a prerequisite. All workspace tests are being checked with the localhost-only network fixture excluded because sandbox binding is unavailable; this exclusion is not a network acceptance result.

Workspace result: 184 passed; localhost network fixture explicitly filtered. This run does not validate that fixture.

## 2026-11-09 exchange connection integration

- `cargo test --workspace --offline`: 194 passed, 1 existing ignored; loopback tests run with local port permission.
- `cargo fmt --all -- --check`: passed.
- `cargo clippy --workspace --all-targets --offline -- -D warnings`: passed.
- Connector fixtures cover canonical venue input equivalence, exact signatures/units, book gaps, durable environment isolation, duplicate fills, unknown fees, bounded history cursors, account valuation rejection, private recovery latches, missing-order ambiguity and durable service request debit retention.
- Kraken live read-only REST/WS smoke: HTTP 200, five-second capture replayed as 1 snapshot plus 3,924 deltas, no invalid book. Kraken demo returned HTTP 301 and Binance demo HTTP 451; neither was bypassed.
- Private credentials and real account execution were not exercised. Independent watchdog process deployment remains unverified. Dependency audit CLI and the declared MSRV toolchain are not installed locally; those checks remain CI responsibilities.

## 2026-11-09：入口迁移检查（历史记录，不代表 Q4 完成）

- 唯一目标应用已统一为 `exchange-connectors`；`mm-core` 模型作业通过统一 `Model` 子命令暴露。已移除旧 `binance-mm` / `joint-model` 可执行文件，代码、示例和文档中不保留对这些入口的生产性引用（历史回归保留于 `tests/legacy-regression`，不作为交易运行时）。
- `examples/kraken-service.json` 与 `examples/binance-service.json` 保持合成观测-only：`private: false`，全部能力 `false`，不编辑为可交易；`stop_file` 与 `core_wal`/`evidence_wal` 路径按交易所分开，绑定身份与核心 `contract.identity` 一致。
- `README.md` CLI 示例与 `crates/exchange-connectors/src/main.rs` 当前子命令一致（Watchdog、Control、Model、Serve、Query、Capture、Replay）。
- MSRV：工作区声明 `rust-version = "1.94"`，本机仅安装稳定 1.98，**未在本地验证 MSRV 1.94**，不宣称已验证，留待 CI。
- 全测试：`cargo test --workspace --offline` 全部通过（当次记录，非本次全量复验）。
- 实盘条件（真实费用、延迟、净优势、容量、尾损）标记为 `实测待验收`，需要真实账户授权；本轮不编造任何数字，不宣称盈利、Sharpe、胜率或容量。


## 2026-11-09 unified entry and directory migration

Removed the binance-mm and joint-model executables. The default application is exchange-connectors, with model jobs delegated to mm-core. Historical protocol/lifecycle tests, synthetic old-schema fixtures and proof logs are isolated in tests/legacy-regression, an unpublished library outside the production dependency graph. A clean duplicate main worktree was removed with git worktree remove; main branch history was preserved. Stale executable artifacts and Finder metadata were removed.

Added reusable stream workers and the continuous single-writer evidence service. Validation: workspace tests 212 passed, no failures; workspace fmt and strict all-target Clippy passed; the unified offline replay/model smoke passed. Read-only Kraken live service test completed with 6 evidence records, zero processing failures and the account reconciliation lock retained. This is evidence-service acceptance only, not automatic trading or private-account certification.

Final service-driver increment: 213 workspace tests passed, 0 failed, 1 existing ignored. Strict workspace/all-target Clippy, fmt and unified offline smoke passed. Added a typed owner control socket and an optional shared-scheduler execution driver; direct control-event transport admission is rejected. Kraken read-only service resume reused both WALs, ingested another 6 records without processing failures and retained reconciliation lock. No private credentials or live trades were exercised. At that historical checkpoint automatic recovery/bootstrap/watchdog were still pending; their code was subsequently added. Current acceptance gaps are listed in IMPLEMENTATION_STATUS.md.


## 2026-11-10：全量文档与代码设计合同收敛

核对全部现行Markdown、合成说明、CLI/配置与workspace边界。清理README/连接指南中恢复/watchdog仍未实现的旧说法、无效control示例引用和不可启动的watchdog配置示例；重写现行状态与故障验收，删除重复的旧状态/模型手册/待办块和旧独立集成报告。源码缺陷审查和有日期的执行证据仍保留，不作为当前指令。

最终设计补充调度/四类时间/背压、启动/控制权限/退出、发布与兼容恢复、模块依赖/归属、公共接口/类型化错误、数据schema和验收追溯；模型计算完整性、数据估计和上线流水线仍统一在Q0–Q4。管理文档明确七项任务的冻结接口与交付依赖；具体trait/DTO/endpoint manifest等保持实施交付状态，不宣称全部代码合同已经冻结。

验证：12份Markdown本地链接/示例引用/代码块/冲突标记检查通过，最终设计18个主章节连续、67个编号子节无重复；两份service JSON身份一致、public-only、全部交易能力关闭。git diff --check通过。三个合成脚本verify_architecture_decisions.py、verify_qvi_contract_examples.py、evaluate_design_scenarios.py执行通过。官方资料小范围复核来源在DOCUMENTATION_AUDIT.md，不等于全API认证。

只修改文档与统筹要求；未运行新一轮Rust全量测试，其他agent的未提交测试不纳入此次文档提交。未使用私有账户凭据或发送订单。项目P0和真实验收缺口保持开放。

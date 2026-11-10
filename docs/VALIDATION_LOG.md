# Binance 实施验证记录

> 本文件是历史验证证据；旧设计版本、旧章节编号和当时实施顺序不具现行规范效力。唯一当前设计见 FINAL_SYSTEM_DESIGN.md。


旧 Kraken 测试记录随旧源码归档到 /private/tmp/binance-migration-legacy-20261107，不能作为 Binance 验收。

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

修订方案见 FOUNDATION_REVIEW_AND_PLAN.md，保留事实/推断分离并补齐容量、单位、Mark T、重复语义、归档及安全实施顺序。新增 binance-protocol/market.rs、public_facts.rs、archive.rs 和 tests/public_truth.rs；修改 Book、capture、Journal、Recorder、CLI 和显式容量示例。

新增 8 项测试实际通过：独立字段精度和资金费时间；q/nq/缺失/重复/冲突/缓存淘汰；未知区间不被零星价位桥接；24 种公共/私有交付交错；30 种快照缓冲切点与序列丢失；schema 2 原始与标准化/快照提交/时间/封口及重复回放；Book 与队列容量失效及异常退出 join；活动写者归档拒绝、真实 Zstd 压缩/解压双哈希、manifest 修改与归档篡改拒绝。

`cargo test --locked --workspace` 共 89 项通过，含本机回环 TLS/WebSocket。fmt、all-target clippy（deny warnings）、diff 检查通过。Zstd CLI 为本机 1.5.7；归档测试需要安装该程序。新增代码未添加 Rust 依赖。使用 rustc 1.98，未复验声明的 MSRV 1.94。全部新行情/私有 fixtures 是合成数据；未访问真实账户、上传 S3 或发送交易，不将这些结果解释为联网生产验收、长期稳定性或 P99 性能证据。

内存口径：Recorder 限制排队序列化字节，不声称等于进程 RSS；示例 64 MiB writer/32 MiB bootstrap/4096 dedup/100000 Book 价位是明确的待测工程容量，不是已验证硬件能力。capture/replay 封口时计算整簿 hash，不在每个事件上做整簿序列化。

## 2026-11-08: shared request budgets and Fable handoff

Isolated branch codex/shared-request-budget based on foundation 51ba73f / PR #12. New request_budget.rs, eleven independent tests and integration contract. Covers shared IP/account/connection dimensions, fixed windows with uncertain server time, atomic reservations, retained attempted/UNKNOWN/rejected debits, additional recovery-plan headroom, rule/serial/time-domain rechecks, cooldown, counter reconciliation, restart gating and terminal-identity retirement. The finite two-request reference enumerates 4,800 combinations, including attempted/unknown first requests. Late serials cannot target reused names after safe retirement.

`cargo test --locked --workspace`: 100 passed, including local TLS/WebSocket and actual Zstd tests. fmt, all-target clippy with warnings denied and diff checks passed. Rustc 1.98; MSRV1.94 not locally verified. No Rust dependency changes, venue quota constants, account connection, live send or cloud upload. Unknown response-counter overlap is retained conservatively and may bind request capacity; this is explicitly reported rather than guessed away. #14 still needs actual capability costs, timing/header evidence and atomic WAL/send integration.

Published Fable-available child issues #13-#16 and own claim #17; parent #5/#8 have coordination comments. New issues are available tasks, not proof of Fable acceptance. Pending PR/main capabilities remain separate.

## 2026-11-08: reviewed integration candidate

Combined PR #3/#4/#10/#11/#12/#18 on an isolated worktree, preserving both structural-sharing/active-index performance changes and all safety/command-generation fields. Added four independent integration regressions and fixed corrupt-budget restoration plus zero-jump CTMC reward overflow. Explicit Zstd installation added to CI.

Local candidate checks: 112 workspace tests passed (one manual performance test ignored in normal run); manual release complexity test passed separately; fmt, all-target clippy, docs with warnings denied, release build, CLI smoke and diff checks passed. GitHub stable/MSRV/audit checks are still required on the published candidate. Details and scope limits: INTEGRATION_REVIEW_20261108.md. This does not validate account execution or production operation.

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

新增 joint/smdp.rs，并接入现有 joint-model Job::SolveObservableSmdp，提供 examples/observable-smdp.json。实现有限信息状态 DAG 的物理时间终点、观测一致性、隐奖励积分、区间首次越界概率、后向最优值及共同策略评估。新增四项回归，覆盖隐藏路径泄漏、不同等待时间、首尾风险恢复、零时间环/概率缺失/终端未解决和不支持策略拒绝。该模块仅为 Q2 参考能力，尚非完整系统；缺口见 MODEL_LAYER。旧参考函数有回归调用，暂不以删除测试的方式清理。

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

## 2026-11-09：Q4 最终清理与发布验证

- 唯一目标应用已统一为 `exchange-connectors`；`mm-core` 模型作业通过统一 `Model` 子命令暴露。已移除旧 `binance-mm` / `joint-model` 可执行文件，代码、示例和文档中不保留对这些入口的生产性引用（历史回归保留于 `tests/legacy-regression`，不作为交易运行时）。
- `examples/kraken-service.json` 与 `examples/binance-service.json` 保持合成观测-only：`private: false`，全部能力 `false`，不编辑为可交易；`stop_file` 与 `core_wal`/`evidence_wal` 路径按交易所分开，绑定身份与核心 `contract.identity` 一致。
- `README.md` CLI 示例与 `crates/exchange-connectors/src/main.rs` 当前子命令一致（Watchdog、Control、Model、Serve、Query、Capture、Replay）。
- MSRV：工作区声明 `rust-version = "1.94"`，本机仅安装稳定 1.98，**未在本地验证 MSRV 1.94**，不宣称已验证，留待 CI。
- 全测试：`cargo test --workspace --offline` 全部通过（见下方结果行）。
- 实盘条件（真实费用、延迟、净优势、容量、尾损）标记为 `实测待验收`，需要真实账户授权；本轮不编造任何数字，不宣称盈利、Sharpe、胜率或容量。


<details>
<summary>2026-11-09 consolidation: superseded implementation status</summary>

# 当前裁决与实施摘要：2026-11-08

## 2026-11-08 双所连接增量（本地实现，待审核）

`exchange-connectors` 已提供 Kraken Futures / Binance USDC 的公共及私有连接、签名查询、采集/回放、规范化事实与共享内核发送门；旧 Binance 网络实现改为共享模块重导出。Kraken 公共 WS 已只读实测，私有账户、完整重叠对账、deadman/watchdog 和持续交易调度仍待验收。具体能力与限制以 [EXCHANGE_CONNECTIONS.md](EXCHANGE_CONNECTIONS.md) 为准；下方历史“尚未实现”描述不再代表连接层现状。

唯一目标是 FINAL_SYSTEM_DESIGN 第5–8节的观测尺度 QR-Hawkes、局部联合队列/执行后验和有界 Bellman 搜索。以下历史记录中 direct、MPC、完整桥接及连续网格的旧目标均已被替换，不再等待晋级。源码尚有依赖迁移，不能宣称已全部删除。

本轮已实现共享 CompiledTree 的有界可行策略改善：复用相同财富和全会话风险评估，提供截止时间、评估预算及停止原因。尚待接入唯一运行时、联合多节点移动、分片树构造与版本重认证；观测尺度批次核/局部后验估计也尚未实现。首个代码增量不是完整系统交付。验证：182项通过，1项原有忽略；全局fmt与严格clippy仍有既有失败，详见VALIDATION_LOG。

后续顺序：观测批次与局部执行核→继续价值与有界联合搜索贯通→删除旧控制分派及无调用模块→Kraken事实/恢复/发送闭环→逐所校准与经济验收。保持风险和账务合同，不保留备用模型路线。

# 实施状态：2026-11-08

当前唯一设计基准为 FINAL_SYSTEM_DESIGN.md（2026-11-08 联合模型与库存 QVI 重写），交付阶段为 Q0–Q4。本文记录实现事实，不定义旧 A/B/C、固定继续策略或 MPC 的生产路线。以下旧 B/D 编号及日期段落仅为历史实施记录，不代表当前远端 main 状态；本轮未重新核验远端合并。新信念状态、物理时间、风险增广的完整 QVI/SMDP 尚未验收。

新增需求（2026-11-08）：Kraken 优先、双交易所统一内核合同已写入 FINAL_SYSTEM_DESIGN 第 2、16 节。共享内核依赖隔离、Kraken 公共/私有/执行适配、逐所模型校准及跨适配器一致性测试均待实施；本次为文档变更，不代表已接通 Kraken。Binance 在线测试因用户当前不可达而待验证。

| 阶段 | 实际状态 |
|---|---|
| B0 | 部分：depth、普通私有执行事件解码、精确单位、LIMIT 基础过滤器、REST HMAC、HTTP 分类；exchangeInfo 编译器已实现基础 LIMIT 过滤器并保留其他过滤器；完整 capabilities、其余过滤器与全部私有事件待实现 |
| B1 | 部分：L2 快照/增量序列、失效锁存、原子更新和离线 replay CLI；已加入公共 TLS/WebSocket 采集、有界日志线程、原始行情日志与封口校验回放；已加入有限快照 coverage 和独立 tradable 判定；模型参考流消费待实现 |
| B2–B3 | 已有经济等价账本、迟到费用合并、hash-chain WAL、持久 intent/send-attempt、离线恢复、规则版本检查、敞口预留，以及 ES/维护保证金算子。已有原始私有帧持久回放、订单身份绑定、乱序逐笔/累计缺口合并、账户部分更新及恢复锁存。尚无真实私有连接、REST 钱包/逐仓闭环对账、完整风险审核、生产恢复和网络执行。 |
| B4 | main 已有 joint 离线检查点：QR-Hawkes、共同核稳定性证书、数量标记尾部、共享 FIFO/撤单分配、潜在路径观测桥、隐状态、删失延迟、稀疏 CTMC、拟合及制品。真实流适配、条件撤单标记归一化、完整校准、误差和可识别性验收、生产接入仍未完成；见 GitHub #6、#7 |
| B5 | main 已有联合 rollout、有限 Bellman/续值插值、整数全域 anytime 搜索、动作 DAG、留出评估和 Proposal。自适应时域、计算截止控制、完整前缀可达集合和独立账户安全核接入仍未完成；见 #7、#8 |
| B6 | 未进行账户连接或实盘；没有真实盈利与容量证据 |

模型检查点合入后有 58 项测试；本轮增加 CTMC 收益截断误差回归。实际运行结果见 VALIDATION_LOG。不能将参考算子或合成测试称为已经完成的生产联合模型。

CLI 已有 replay、scenario、recover、capture 和 replay-capture。scenario 仅处理离线合成事件；SendAttempt 只记录状态，不发送网络请求。recover 只重建状态，不授权恢复交易。

新增风险算子尚未组成完整保证金/尾损/健康/限频联合安全内核，不能用通过敞口检查替代通过全部安全要求。队列和变点是条件参考算子，不是已经校准完成的主联合模型。

资金账本新增显式 money scale 构造器，支持 18 位十进制资金单位；费用无法精确解析时保留原文并记录成交，迟到费用只扣一次。生产账户对接仍待完成，旧离线场景继续使用显式合成单位。

2026-11-07 私有处理增量：`replay-private` 按声明的资金精度处理原始 NDJSON；未知事件或解析冲突持久化为恢复问题。累计缺口在逐笔补齐后解除，孤儿订单、账户差异与关键事件故障仍保持锁存，不用计时器清除。取消发送不因缺手续费或规则版本更新而被新风险检查拦截。此入口仍是离线工具；尚未实现经 REST 证据核验后解除恢复锁的完整流程。

L2 的 `ready` 仅表示序列桥接；`tradable()` 还要求两侧最优价位在已知覆盖范围内。不能将外层零星更新扩展为连续覆盖。盘口增量先校验所有变更及潜在交叉，再提交受影响价位，不再复制整本盘口。

2026-11-08 协作检查：远端 main 为 6df3562，包含 PR #1/#2；#3（CI/依赖安全）和 #4（运行时性能）仍待审，claude/quirky-gates-k1vxpb 的参考流、Markout、轮换与日志批处理改动尚未合入。协作总控 #5，具体任务 #6–#9；是否认领以 issue 评论为准。完整流程见 COLLABORATION.md。

2026-11-08 模型合同增量：joint 目录已有 Hawkes、潜在路径过滤、共享队列、CTMC、延迟、训练、制品、续值和 MPC 实现，但上述旧表尚不能作为这些代码的逐条验收结果。本次补强观测去重、参数有限性和制品支持域校验，60 项离线测试通过，网络测试受沙箱监听权限限制。B4/B5 保持实现中；完整规范覆盖与生产接入尚未验收。

2026-11-08 条件撤单实现增量（codex/conditional-cancellation-marks，依赖 #10）：联合预测、潜在路径训练和状态相关 CTMC 编译已使用同一物理支持条件 law；不再截断超量撤单或把空价位撤单当自循环。训练支持上下文缺失时拒绝计算，CTMC 数量域外质量保留为 unsupported。此项对应 #7 的一个缺陷；真实流适配、账户执行恢复、截止控制、校准和经济验收仍未完成，B4/B5 不标记完成。

2026-11-08 系统恢复增量：已实现独占锁下原 WAL 校验续写、持久重启边界和离线 resume CLI。重启保留 UNKNOWN、阻止新增风险并允许取消；残缺日志失败关闭。尚无真实账户恢复证据解除锁存、私有连接和生产执行闭环，整个系统仍未完成。

2026-11-08 命令代际增量（实现，待独立审核）：每张订单的每轮 Prepare/Cancel/Amend 分配持久递增代际；CommandResult 必须关联当前代际、已有发送尝试和非空证据来源。拒绝旧代际、冲突重复和缺失逐笔成交的确认；拒绝撤单不释放剩余风险，拒绝改单恢复旧数量且不回滚成交。非终态 ObserveOrder 保留管理命令的 pending/UNKNOWN，不将查询时的 Live 状态当作命令失败。该结果接口尚待真实传输/协议适配器接入，证据字符串只是来源记录，不是自动验证 REST 证据的实现；恢复锁仍须后续完整账户对账才能解除。

2026-11-08 执行安全优先增量：新增 safety.rs，接通 WAL 的健康许可、deadman 请求/确认代际、共享损失/试验/保证金预留，以及策略之外的应急动作/减仓 intent。安全模式发送强制带单调时间；私有/账户/资金变化使旧许可失效；UNKNOWN 禁止释放预算或重复减仓。新增 11 项故障测试，完整 workspace 81 项通过。详细覆盖与生产阻塞见 EXECUTION_SAFETY_ACCEPTANCE.md。尚无真实倒计时/减仓传输、独立看门狗进程、完整前缀风险审核或 REST 账户恢复闭环；B2–B3 保持实现中，不以本地故障测试替代实盘能力。

2026-11-08 研究与交付修订（仅文档）：用户确认历史主要障碍为执行、数据和工程未完整贯通。FINAL_SYSTEM_DESIGN 新增第 28–34 节：先完成数据/费用事实与单订单生命周期闭环，再做直接联合结果模型和固定继续策略的一步改善，结构核及多单 MPC 按增量证据晋级。现有 `holdout_seeds` 只是模拟路径留出，尚无真实时间外及账户策略证据。D0 部分实现；D1 未贯通；D2–D4 未验收。本轮没有新增 live 入口、运行账户实验或生成盈利结论。远端同步与 PR/issue 读取未成功，判断限于本地工作区；不覆盖原有未提交代码。

2026-11-08 用户工程底座方案审查与实施：当时的底座修订已合并进现行 FINAL_SYSTEM_DESIGN.md 第 15 节，独立设计文件已移除。新增公共协议精确字段类型与独立 PublicFacts，接入 capture schema 2 的原始—标准化—快照提交—事实封口校验；旧 schema 1 保留原 depth 验证范围。Book 新增 generation、显式 knowledge、受连续 coverage 限制的 observed sweep 和资源失败关闭。新增流式日志读取、采集 serialized-byte 预算、异常退出 worker join，以及本地 Zstd 双哈希归档及 manifest 校验 CLI。新增 8 项合同/集成测试，完整 workspace 89 项通过。尚未完成云端归档、无缝分段、实际账户与生产执行闭环，不称为整个修订方案完整落地。

2026-11-08 handoff/request-budget increment: Fable-available child issues #13 private/REST recovery, #14 transport/deadman/emergency, #15 continuous archive/operations and #16 independent acceptance were published under #5/#8; no acceptance or GitHub identity is assumed. Codex #17 adds request_budget.rs and isolated tests. It implements versioned shared windows, uncertain accounting-time coverage, atomic admission, protected contingency, serial-correlated attempts, UNKNOWN debit retention, conservative counter merging, restart gating and safe identity retirement. It is an independent component, not a live transport integration; #14 must bind its state atomically to command WAL before socket writes. See IMPLEMENTATION_STATUS.md and tasks/shared-request-budget.md. Foundation PR #12 and other pending PRs are not merged-main capabilities.

2026-11-08 reviewed integration candidate: PR #3/#4/#10/#11/#12/#18 combined with semantic conflict fixes, four new integration regressions, 112 passing ordinary tests and separate release complexity validation. Status is an integration candidate until its PR and CI confirm merge; see INTEGRATION_REVIEW_20261108.md. Conditioned cancellation law is present in this candidate; live execution and recovery/cloud gaps remain. Active WIP model branches are excluded.

2026-11-08 模型层实现增量（本地实现，待审核/真实数据验收）：新增 outcome/direct/decision/bridge/adaptive/evidence；提供策略条件的直接多状态联合结果基线、完整订单轨迹标签、分段危险率与 GAM/联合 softmax、时间隔离选择及最终留出、时间块模型集合、固定继续策略配对一步改善、合法规模支持统计、账户窗口收益/校准。结构核统一条件撤单 law 的采样、增强路径似然与 CTMC，新增后验 kernel 哈希/历史校验、累计成交 bootstrap 与 ACK 代际/终态保护、因果替换订单槽约束和配对稳健 MPC。可运行合成端到端示例为 examples/model-workflow.json，接口与限制见 IMPLEMENTATION_STATUS.md。本轮未修改基础设施实现。B4/B5、D3/D4 保留实现中/实测待验收；有限经验直接支持、结构模型未决初态接入、真实时间外/容量/尾部与延迟验证均不能由合成结果替代。远端 fetch DNS 失败，连接器 PR/issue 读取无访问权限，本次未声称完成远端协作审核或合并。

## 2026-11-08：唯一设计与经济评估重写（文档完成）

完成目标规范的整体替换，合并底座合同，统一收益、频率、资金容量、费用敏感性、风险压力、统计及验收指标；所有金额表是显式假设情景。增加 scripts/evaluate_design_scenarios.py 复算入口。未取得本账户真实费率或连续交易轨迹，真实收益/频率/回撤/容量均未识别。既有 direct/decision/finite_bellman 等只按其实际离线能力记录，不升级为完整控制器。Q0 的规范已形成；Q1–Q4 未验收，风险委托未配置不授权交易。起始 Git index 有代码/文档未完成合并，本次未解决、暂存或提交；相邻 main 工作树未修改。

## 2026-11-08：六项 QVI 成立性合同审查（设计完成，模型未验收）

依据用户附件，将观测信念、动作条件动力学、决策可识别性、价值保持压缩、联合 mark/盘口/执行路径风险和算子/策略证书直接融入唯一设计相关章节。明确隐藏收益不得泄漏、统计条件不自动等于动作因果响应、未拒绝历史增益不证明充分性、相对改善不等于域内最优、风险证书与期望价值证书分开。新增标准库有理数反例复核脚本；生产模型/数据/控制器未因此完成验收。收益及频率仍是原有假设情景，没有新增实测或盈利预测。未修改 Rust/Cargo、处理 Git 合并或发送订单。

## 2026-11-08：物理时间可观测 SMDP 首项实现

新增 joint/smdp.rs，并接入现有 joint-model Job::SolveObservableSmdp，提供 examples/observable-smdp.json。实现有限信息状态 DAG 的物理时间终点、观测一致性、隐奖励积分、区间首次越界概率、后向最优值及共同策略评估。新增四项回归，覆盖隐藏路径泄漏、不同等待时间、首尾风险恢复、零时间环/概率缺失/终端未解决和不支持策略拒绝。该模块仅为 Q2 参考能力，尚非完整系统；缺口见 MODEL_LAYER。旧参考函数有回归调用，暂不以删除测试的方式清理。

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


## 既有模块接口与边界（合并记录，不定义目标架构）

# 模型层实现与接入合同

本文仅描述已有离线实现和接入缺口；唯一目标规范为 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)。原有 fixed-continuation/MPC 入口是研究基准，不是另一生产架构。完整信念、物理时间与风险增广 QVI/SMDP 的迁移按总设计第 7、16、17 节验收。

总设计 3.3、5.3、6.4–6.5、7.2–7.4 的六项合同已定义，现有实现尚未通过这些合同的完整验收。有限反例复核脚本只提供数学示例，不把当前离线 Proposal 升格为生产策略证书。

## Hawkes/执行核到控制器的接入

运行：`cargo run --locked --bin joint-model -- --input examples/connected-hawkes.json --maximum-input-bytes 100000`。示例是低事件率合成核，仅演示接线；其零收益不是市场结论。

`solve_connected` 接收现有 HiddenModel、经过 kernel hash 校验的 Belief、Simulation、固定复核时刻及每层合法候选计划。connected 模块用原 control::rollout 从起点重放共同前缀，在下一复核时刻截取真实 Delivered；不另写 Hawkes、队列或延迟引擎。在途命令、生效/ACK/私有通知、共享 FIFO、Funding 和已解析退出沿同一随机路径保留。所有候选使用同一批后验假设及 seed；观测节点按实际已交付快照分组并重新归一权重，不按隐藏奖励分组。奖励统一在完全解析的叶端入账，不重复扣 markout/退出。

这是有限场景树近似：后验是给定采样场景的条件分布；完整 Delivered 快照代表固定复核时刻的受限观测权限，未证明对真实连续信息充分。控制值只对保留的候选/采样/时间域成立。前缀重放牺牲计算效率以保持核一致性；节点和 rollout 容量超出失败，不签发最优证书。 Initial execution now supports a supplied joint ExecutionState posterior; see the initial execution contract below.


任何路径失败都使整个候选标 unsupported 并记录原因，不删除该路径后重新平均。全节点无支持动作则失败；存在 rejected 候选时不向外提供可用 root_plan。独立 holdout seeds 与搜索集分离，冻结策略遇到新观测则报告 unsupported_paths，整体收益/风险统计返回 null，避免选择性报告。当前精确快照匹配可能在真实连续行情中频繁失去支持；没有用未经验证的最近邻补洞。

Report 绑定模型、Belief、请求的 SHA-256 与 expires_at；root_plan 再次核验全部输入及留出支持，只输出建议计划。真实规则、账务、安全/WAL 授权仍由独立执行内核处理。风险输出为样本路径最大损失/mark-margin 越界频率，不是统计置信界、强平机制证明或风险委托验收。一般受约束场景树优化及统计/压缩证书未在此入口实现。

## 物理时间可观测参考入口

`cargo run --locked --bin joint-model -- --input examples/observable-smdp.json --maximum-input-bytes 100000`

`solve_observable_smdp` 使用同一 CLI 的有界输入/新文件输出机制。`joint::smdp` 对显式有限信息状态图按纳秒物理时间后向求解；每个节点必须推进时间，所有叶节点在声明终点有已解析退出价值。相同动作下相同交付观测及时间不能映射到不同信息状态，隐藏收益和首次越界标记只被积分。`evaluate_policy` 可在同一可执行策略下比较不同模型。它不能验证调用者提供的观测标签是否真实完整，也不证明完整后验充分性。

输出为期望财富、动作及路径越界概率的保守 union 上界；该上界不假设隐藏越界与未来独立。`solve_constrained` 对完整有限确定性策略及其会话开始时随机混合穷举，在一个会话风险上界约束内优化期望财富。其最优性只限此有限策略类及给定风险上界，浮点计算仍须另行数值误差验收；超过策略容量明确失败。旧事件步 Bellman、重复 horizon 搜索及 adaptive_solve 命令已删除。

`solve_finite_belief` 从显式有限隐状态核，以实际已收观测更新联合后验，生成同一 SMDP 图并调用受约束求解。运行：`cargo run --locked --bin joint-model -- --input examples/finite-belief.json --maximum-input-bytes 100000`。隐藏奖励不参与后验；有独立反例比较无通知和真实信号下的价值差异。状态/分支容量和正质量下溢都失败关闭。

当前尚缺真实 Hawkes/执行/交付到有限隐核的受控编译、一般尾损/保证金约束、压缩与误差证书及生产 Proposal 接入。有限核的条件 Markov 性、动作可行性和观测 law 仍是输入假设，不能由编译器证明真实市场满足。

## 可运行入口

在仓库根目录运行：

旧 direct_workflow CLI 与示例已于 2026-11-09 删除。下列内容仅保留历史能力记录。


`--output <新文件>` 可将 JSON 结果落盘，已有文件不会覆盖。示例是完整合成订单轨迹，依次执行训练、模型选择、最终时间留出、配对路径搜索及动作建议。模型、策略、费用、规则、特征、数据来源、支持域与依赖版本全部随结果保留。示例选择 1 lot；2 lot 的不利边际来自成交条件样本，非固定尺寸规则。此结果不代表真实市场校准或盈利。

独立 job 类型：

| 类型 | 输入 → 输出 |
|---|---|
| `fit_direct` | 完整 episodes、候选 GAM/危险率结构、时间切分 → 带哈希模型、选择分数、经验截距基线 |
| `fit_direct_ensemble` | 至少两个训练时间块、重采样数和 seed → 时间块 bootstrap 模型集合 |
| `score_direct` / `holdout_direct` | 模型、episodes → 联合离散对数分数、未支持/缺口数；后者强制晚于模型选择截止 |
| `solve_direct` | 多个直接模型、固定继续策略、初始可得状态、候选与基线、两组 seed → 版本化一步改善建议 |
| `direct_workflow` | fit + final holdout + decision → 完整离线证据包 |
| `infer_snapshot` | Book 的覆盖视图、联合排队/发布时间/年龄假设 → Hawkes/队列联合初始后验 |
| `infer` / `adaptive_infer` | 按接收顺序的批次 → 联合后验及数值诊断；自适应不稳定时保留旧后验 |
| `fit_market` | 明确标为潜在路径/增强路径的完整盘口轨迹 → 含条件标记与撤单分配的精确路径拟合 |
| `fit_exact` / `fit_aggregated` | 可观测潜在事件 / 聚合观测 → 对应似然拟合；无盘口的 exact 入口拒绝撤单通道 |
| `evaluate` / `solve` | 共同结构核、观察适应的继续策略、整数域 → rollout/固定继续策略搜索（研究基准） |
| `marginal_lots` | 嵌套成交的联合每 lot 净值 → 每单位成交概率、条件净值、边际及总价值 |
| `economic_report` | 同一经济账本给出的连续账户窗口 → 净财富变化、全成交分母、资本/库存/停机、时间块标准误 |
| `calibrate_outcomes` | 预测成交量 PMF、实际成交量与损失 → Brier、随机 PIT、尾部超限、未支持结果数 |

`job.rs` 是各入口的完整 serde schema；JSON 使用枚举的 snake_case job 名。所有入口都没有交易凭据或网络写权限。

## 模块与设计对应

| 模块 | 实现内容 | 对应规范 |
|---|---|---|
| `outcome` | 自融资现金、可观测订单状态、部分/反复成交、价格更新、取消竞态、UNKNOWN、主动退出、迟到现金、完整 episode 校验、统一 Predictor trait | 3–4、6 |
| `direct` | 分段危险率、正则 GAM 特征、等待时长条件 softmax 联合标记、完整路径似然、右删失暴露、时间隔离选择/最终留出、bootstrap、有限支持、合法整数候选计数 | 6、8、14 |
| `decision` | 固定 π0 的一次改善、共同会话终点与尾部解析、每模型的配对差和标准误、infθ[Jθ(a)−Jθ(a0)]、尾损、排序翻转、完整候选摘要与依赖检查 | 7–8、14、17 |
| `bridge` | atoms/ticks/lots 的显式转换、普通成交 nq 聚合、接收时钟/源游标、受 coverage 限制的盘口、联合自身发布与队列假设、参考币种换算 | 3、6、9、15 |
| `hawkes` / `market` / `inference` | QR-Hawkes、共同稳定性证书、共享 FIFO、条件撤单标记/分配、隐藏状态/变点、延迟源状态桥、历史暖机、后验哈希与原子更新 | 5–6 |
| `ctmc` | 稀疏有限条件生成元、状态条件标记积分、显式支持外吸收态、uniformization 及概率/奖励单位的独立截断界 | 5、7–8 |
| `training` / `artifact` | 精确/聚合/增强路径拟合、时间结构选择、重采样、参数重暖、哈希和激活检查 | 5–6、14 |
| `control` / `mpc` / `adaptive` | 延迟命令 DAG、代际与终态 ACK、逐前缀保守约束、顺序/重叠替换、联合 rollout、Bellman/续值插值、合法整数 anytime 搜索、自适应数值研究 | 7、13、17 |
| `evidence` | 边际 lot 恒等式、连续账户窗口核对、费用/资金不重复扣除、时间块误差、校准、固定窗口晋级规则 | 9–14 |


## 基础架构需要交付的输入

1. **统一可得时间轴。** `State.time`、episode 边界、训练/选择/最终评价截止及 Proposal 过期时间必须在调用方建立的同一可比时间轴；跨进程 monotonic 原值必须先映射，不能直接混用。episode 的特征是该边界当时已经到达的信息，事后特征不能回填。
2. **版本化事实。** 传入 book/private/account/rules/model/mandate 依赖。执行前用 `Proposal.check_versions` 检查最新依赖、模型哈希、策略版本和有效期，再交独立安全核。建议不改变事实、预留、订单 ID 或 WAL。
3. **同一经济账本的标签。** 每步 mark 用实际成交、退出、费用和其他现金重建下一状态；`Episode::validate` 校验全链。`close_value` 是含退出费用的可执行库存估值；mark price 只用于 W_mark。估值覆盖不足应中止/标缺口，不填写零。
4. **完整生命周期。** 未完成命令、剩余量、库存与 `unresolved_cash` 不可丢弃；真正未解决的最后一段给显式删失原因。价格变化不是订单吸收态，Cancel 请求不是 Cancel 生效。最终会话先处理残单再退出；资源或尾部支持不足返回未识别，不将其变成零损失。
5. **观测适配。** `Adapter::convert` 接收规范化普通成交，按同批 side/price 合并而非推断原始订单数。nq 缺失、不可精确转换至所选整数模型网格、重复/旧 ID、时间回退均拒绝且游标不变。depth 证据以模型 ticks/lots 的上下界提供，只能来自已知 coverage。跨流 source 窗口及补数/断档处置由事实层提供。
6. **排队不是事实。** `Snapshot.scenarios` 联合给出每张订单的前方外部量、实际优先顺序、自身已经发布的量、外部年龄假设及权重。只从 public depth 扣除该假设中已经对齐发布的部分；同一原生改单的两代不可同时入场。既有累计成交单独作为 bootstrap offset，后续不同改单代际共享一个 lifetime 成交计数。
7. **选择范围。** 直接离线基线只声明单订单 Post/Keep/Cancel/Wait/Exit 的支持；`direct::actions` 统计完整合法数量区间并报告没有证据的数量。Amend、重叠替换和多单控制由结构路径后端研究。该基线不要求伪造潜在 L3/Hawkes 路径。

## 数值与统计边界

- 直接基线的联合结果是**有限经验原子分布**，其连续输入由 GAM 条件化。未来价格、费用或特征超出该离散/特征支持会显式报告未支持；没有把最大历史数量当物理上限。它不是已校准的连续市场生成器，支持外尾部误差没有已知上界。Proposal 将统计估计、结构错设及未见尾部界保留为 null；模拟标准误不替代这些误差。
- 右删失贡献生存暴露，取消按该策略的真实结果记录，不补造“若一直挂着”的收益。区间/左截断时延由 `latency::Hazard` 支持；直接 episode 使用精确本地交付边界或最后一段右删失，不将不确定交易所生效时刻当精确标签。
- 撤单标记的可行集合 C(D) 限定数量不超过对应价位外部量；Z(D)=Σv∈C p(v)。Z>0 时条件标记 p(v|D)=p(v)/Z(D)，通道强度不变；Z=0 时关闭该通道。采样、增强路径似然和冻结 CTMC 共用这一合同。禁止裁小数量或把不存在价位的撤单变成 self event。
- `Belief.kernel_sha256` 防止把同维度旧参数记忆交给新参数；保留历史必须可重暖，checkpoint/质量/维度不合法均失败。旧版缺少 kernel 哈希的后验需要从初始市场重新 infer；不能补一个哈希跳过校验。
- CTMC 的内存冻结、支持外质量、Poisson 概率尾界和奖励单位尾界分别保留。完整 Hawkes/隐藏状态/非指数延迟仍由共享 PDMP 驱动。均匀化精度不证明真实市场或支持外奖励。
- 同 seed 不等于同一外部事件路径。动作改变事件数、盘口与 RNG 消耗时仍要求每个边际模拟正确；标准误直接从实际配对差计算。稳健值在同一 θ 内先相减再取下界。队列/延迟/参数集合中的排序翻转记录 `decision_unidentified`。
- `adaptive_infer` 的粒子扩展仅作经验数值诊断。事件步 Bellman 和重复 horizon 搜索已移除；物理时间控制只使用 smdp 接口。
- 直接模型的最终留出必须晚于训练及模型选择数据。时间块 bootstrap/标准误需要足够独立块，不能按订单数伪造独立样本。合成示例的 DataKind 永远保留 Synthetic。真实样本不足时不能据此晋级。
- `economic_report` 的输入已经包含实际费用/资金；它只再扣外部净入金和单列运行成本。窗口必须连续并传递相同边界财富，全部 Wait/无成交/残仓/未决均保留。报告的未平库存可执行财富仍是估值。时间块比率标准误使用块影响量处理不等窗口长度。

## 验收状态

代码闭环已有可运行入口、独立数学反例、完整合成轨迹、CLI 及故障输入验证。真实采集、账户恢复、网络交易、生产安全核和部署没有在本轮修改。真实公共事件/自有订单的时间外校准、尾部覆盖、统计可识别性、策略净价值、规模容量及实时延迟，需要用户底座提供数据后实测；因此不将整个 B4/B5 或 D3/D4 标为“验收通过”，也不以测试数量代替这些验收。

已知生产接入边界：结构 rollout 从显式市场/队列和已交付账户事实开始，不自动重建启动前未决网络命令及尚未交付成交的完整联合初始分布。此类初态必须由底座证据与联合后验适配补齐并验证，或使用有相应支持的直接多状态核；不能直接把 UNKNOWN 当成普通已知 Live 订单启动结构 MPC。研究风险/保证金约束保持声明的近似，不替代真实账户的全部前缀安全审核。

## 迁移限制

代码条目是历史实现能力，不表示新规范全部成立；生产只允许一个联合核/奖励/边界与控制入口。优先复用合法搜索、队列机制和账务不变量，补齐可识别估计、信息状态、物理时间终点及约束求解。真实经济证据与算术情景严格分开。


## Joint initial execution state (2026-11-08)

Request.execution now accepts one ExecutionState per Belief hypothesis with the same posterior weight. It carries actual inventory/cash, command history, waiting commands, received ACKs and pending physical/delivery events. rollout_from resumes these through the existing Hawkes/FIFO/latency engine; rollout is the resolved-start wrapper. Search and holdout use the same path. Command history and received ACKs must be common observable facts; latent account states are never passed to policies.

Validation checks resources, identities, clocks, request counts, pending private cash/inventory conservation and lifetime fills. A pending Effective generates its ACK through execute; providing both is rejected. An already effective order may have only its ACK in transit. Residual event times must be conditioned on observed survival, not fresh RTT draws. Initial true wealth is the path baseline; late private notifications update Delivered without booking the historical fill twice.

ObservationGrid explicitly buckets reference price and source age. Account cash/inventory and order/ACK facts stay exact. Tree construction and frozen holdout share observation_key. The grid is hashed and is an information restriction, with no claim of exact state sufficiency or certified value error. Unsupported observations still fail closed.

Run examples/connected-pending.json through joint-model: two equally weighted hypotheses (unreceived fill versus no fill) share the first observation branch; control and holdout values are approximately -0.599 USDC, with four supported validation paths. This is synthetic accounting evidence only.

The caller must still supply a correctly conditioned joint execution posterior. Real-account estimation, permanent UNKNOWN/non-delivery, liquidation dynamics, generalization/error certificates and production authorization are not established by this change.


## 执行接入待办与历史交接（合并记录）

# Remaining work and handoff - 2026-11-08

Historical handoff below records PR #12 / 51ba73f; its remote merge status was not revalidated by the design update. The sole current target and Q0–Q4 sequence are FINAL_SYSTEM_DESIGN.md sections 16–17. This file is an implementation backlog, not a competing design. Main and all unmerged PRs must remain distinct in status reports. Fable has not acknowledged the new available tasks at publication time; no GitHub identity was guessed or assigned.

## Kraken-first implementation order

Target contract: FINAL_SYSTEM_DESIGN sections 2.1–2.2 and 16. These items are pending, not implemented capabilities. Binance connectivity is currently unavailable to the user; its online acceptance is deferred without blocking Kraken development.

| Order | Deliverable | Acceptance |
|---|---|---|
| K0 | Extract venue-neutral facts, contract/account rules, capabilities, model/proposal identity and core dependency boundary | One shared solver/Risk/FSM/WAL implementation; existing Binance offline regressions preserved |
| K1 | Kraken product discovery/rule validation, public snapshot/update adapter and deterministic replay | Verified product/units; venue-specific integrity, reconnect and invalid-book fixtures |
| K2 | Kraken private state and overlapping account/order/fill reconciliation | Isolated ledger/order identity; duplicate/late facts and evidence-based UNKNOWN recovery |
| K3 | Kraken authenticated execution through shared durable/risk gates, cancellation and emergency capabilities | Supported-action mapping, fault matrix, request budgets and independently validated recovery; no fake capability defaults |
| K4 | Same QVI integrated with Kraken observations and separately fitted Hawkes/queue/execution parameters | Artifact identity checks, shared-input equivalence tests, Kraken calibration and Q3/Q4 evidence |
| K5 | Binance adapter convergence and independent calibration/online acceptance when reachable | Same core checks and full Binance-specific acceptance; Kraken results do not certify Binance |

K0–K5 schedule exchange integration within Q0–Q4; they do not replace the system delivery gates. Public development does not require trading credentials; account experiments retain existing explicit funding authorization requirements.

| Priority | Current acceptance gap | Existing capability |
|---|---|---|
| P0 | Continuous public/private/account reactor feeding the joint execution posterior and controller | Public capture, private replay, finite connected control |
| P0 | Overlapping REST/private recovery, evidence-based UNKNOWN resolution and restart unlock | Durable restart and conservative UNKNOWN retention |
| P0 | Live capability/account-mode validation, response reconciliation and authenticated test fixtures | Durable wire binding and signed LIMIT/Cancel/Amend REST library adapter; no live CLI/daemon |
| P0 | Real deadman renewal, independent fenced watchdog and validated MARKET reduce-only transport | Independent safety state and emergency intent; MARKET wire explicitly rejected |
| P0 | Controller-to-execution command scheduling with exact rule/fact versions | Connected advisory plans plus runtime safety/request/WAL socket gate |
| P1 | Joint execution posterior estimation and decision-support/generalization acceptance | Supplied execution posterior and explicit observation grid |
| P1 | Risk-constrained connected policies and statistical/structural/compression certificates | Finite constrained SMDP reference; empirical connected tree |
| P1 | Continuous segmentation, recoverable cloud retention and production telemetry | Local sealed archive validation and bounded capture |
| Before economic acceptance | Account fees/eligibility, continuous independent net performance, tail/capacity and deployment evidence | Synthetic economic scenarios and metric definitions |

The historical published tasks below are coordination evidence, not completion status. The code above has not been deployed and no account order has been sent.

Published tasks:
- https://github.com/highfreqymjz/binance-usdc-mm/issues/13
- https://github.com/highfreqymjz/binance-usdc-mm/issues/14
- https://github.com/highfreqymjz/binance-usdc-mm/issues/15
- https://github.com/highfreqymjz/binance-usdc-mm/issues/16
- https://github.com/highfreqymjz/binance-usdc-mm/issues/17

Claims specify isolated worktrees, baseline SHA, file ownership, interface proposal and independent fault acceptance. No automatic merge, live order, credential publication or cloud upload is authorized by these issues. Existing collaboration parents #5/#8 contain the dispatch links.

## 2026-11-09: joint policy search connected to controller

The shared controller now calls lazy bounded complete-policy search instead of requiring the full policy product to fit before evaluation. It preserves a feasible incumbent on evaluation exhaustion, checks a cooperative monotonic deadline, and reports search_stop and finite_tree_gap in Proposal. A zero gap only covers the supplied finite tree of the selected schedule, not other schedules, model uncertainty or unrestricted actions. The two-decision trap now reaches value 3 with four evaluations; a one-evaluation budget retains value 0 with unknown gap.

Remaining: this is lazy enumeration, not an efficient adaptive neighborhood optimizer. Tree construction is still eager and not preemptible; observed-scale kernel estimation, local execution posterior migration, continuation integration and removal of legacy continuous-grid/direct control dependencies remain incomplete. Existing exact constrain is retained as a test oracle. No live account action was taken.

</details>


## 2026-11-09 unified entry and directory migration

Removed the binance-mm and joint-model executables. The default application is exchange-connectors, with model jobs delegated to mm-core. Historical protocol/lifecycle tests, synthetic old-schema fixtures and proof logs are isolated in tests/legacy-regression, an unpublished library outside the production dependency graph. A clean duplicate main worktree was removed with git worktree remove; main branch history was preserved. Stale executable artifacts and Finder metadata were removed.

Added reusable stream workers and the continuous single-writer evidence service. Validation: workspace tests 212 passed, no failures; workspace fmt and strict all-target Clippy passed; the unified offline replay/model smoke passed. Read-only Kraken live service test completed with 6 evidence records, zero processing failures and the account reconciliation lock retained. This is evidence-service acceptance only, not automatic trading or private-account certification.

Final service-driver increment: 213 workspace tests passed, 0 failed, 1 existing ignored. Strict workspace/all-target Clippy, fmt and unified offline smoke passed. Added a typed owner control socket and an optional shared-scheduler execution driver; direct control-event transport admission is rejected. Kraken read-only service resume reused both WALs, ingested another 6 records without processing failures and retained reconciliation lock. No private credentials or live trades were exercised. Automatic recovery/counter bootstrap and independent watchdog takeover remain unfinished implementation work.

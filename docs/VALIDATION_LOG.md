# Binance 实施验证记录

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

完整 `cargo test --offline --workspace` 39 项通过，包含本机 TLS/WebSocket 测试；`cargo clippy --offline --workspace --all-targets -- -D warnings` 通过。原始结果见 `validation/private-tests.log`。

新增覆盖：乱序累计缺口补齐；撤单期间成交不解除撤单；缺费用不阻塞撤单；账户部分更新不清零仓位或重复增加现金；原始私有故障与孤儿订单经 WAL 恢复仍存在；有限盘口覆盖退化；交叉更新两侧原子拒绝。私有 CLI 合成回放与 recover 输出状态逐字段相等，仓位 20，现金 997999，保留孤儿订单问题。没有连接真实私有账户或发送交易命令。

协议复核来源：[Binance User Data Streams](https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/user-data-streams)。ACCOUNT_UPDATE 为变化项证据；跨消息类型不假设统一全序。现阶段这部分只实现保守合并与恢复锁存，没有声称完成真实账户一致性认证。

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

## 2026-11-08：工程底座方案审查及公共事实层

修订方案见 FOUNDATION_REVIEW_AND_PLAN.md，保留事实/推断分离并补齐容量、单位、Mark T、重复语义、归档及安全实施顺序。新增 binance-protocol/market.rs、public_facts.rs、archive.rs 和 tests/public_truth.rs；修改 Book、capture、Journal、Recorder、CLI 和显式容量示例。

新增 8 项测试实际通过：独立字段精度和资金费时间；q/nq/缺失/重复/冲突/缓存淘汰；未知区间不被零星价位桥接；24 种公共/私有交付交错；30 种快照缓冲切点与序列丢失；schema 2 原始与标准化/快照提交/时间/封口及重复回放；Book 与队列容量失效及异常退出 join；活动写者归档拒绝、真实 Zstd 压缩/解压双哈希、manifest 修改与归档篡改拒绝。

`cargo test --locked --workspace` 共 89 项通过，含本机回环 TLS/WebSocket。fmt、all-target clippy（deny warnings）、diff 检查通过。Zstd CLI 为本机 1.5.7；归档测试需要安装该程序。新增代码未添加 Rust 依赖。使用 rustc 1.98，未复验声明的 MSRV 1.94。全部新行情/私有 fixtures 是合成数据；未访问真实账户、上传 S3 或发送交易，不将这些结果解释为联网生产验收、长期稳定性或 P99 性能证据。

内存口径：Recorder 限制排队序列化字节，不声称等于进程 RSS；示例 64 MiB writer/32 MiB bootstrap/4096 dedup/100000 Book 价位是明确的待测工程容量，不是已验证硬件能力。capture/replay 封口时计算整簿 hash，不在每个事件上做整簿序列化。

## 2026-11-08: shared request budgets and Fable handoff

Isolated branch codex/shared-request-budget based on foundation 51ba73f / PR #12. New request_budget.rs, eleven independent tests and integration contract. Covers shared IP/account/connection dimensions, fixed windows with uncertain server time, atomic reservations, retained attempted/UNKNOWN/rejected debits, additional recovery-plan headroom, rule/serial/time-domain rechecks, cooldown, counter reconciliation, restart gating and terminal-identity retirement. The finite two-request reference enumerates 4,800 combinations, including attempted/unknown first requests. Late serials cannot target reused names after safe retirement.

`cargo test --locked --workspace`: 100 passed, including local TLS/WebSocket and actual Zstd tests. fmt, all-target clippy with warnings denied and diff checks passed. Rustc 1.98; MSRV1.94 not locally verified. No Rust dependency changes, venue quota constants, account connection, live send or cloud upload. Unknown response-counter overlap is retained conservatively and may bind request capacity; this is explicitly reported rather than guessed away. #14 still needs actual capability costs, timing/header evidence and atomic WAL/send integration.

Published Fable-available child issues #13-#16 and own claim #17; parent #5/#8 have coordination comments. New issues are available tasks, not proof of Fable acceptance. Pending PR/main capabilities remain separate.

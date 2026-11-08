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

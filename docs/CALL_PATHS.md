# 生产调用链

从 [CLI 分派](../crates/exchange-connectors/src/main.rs) 的 `run_cli` 开始查。下表按数据流列出关键调用和跨线程交接。箭头也包括队列、持久化和异步回执，不能据此推断同步调用栈。连接层路径相对 `crates/exchange-connectors/src`，核心路径相对 `crates/mm-core/src`。

## 首次配置

- `query instruments` 经 `protocol::metadata::compile` 和 `binance_request_load::parse_limits` 生成合约网格、价格带、清算费和额度窗口。运行时核对规则也经过这些函数。
- `ws-limits` 和命令回执共用 `parse_ws_rate_limits`。容量与已用量分开处理，缺少计数的窗口不提供额度抵扣。`initial_costs` 和 `validate_capability_costs` 共用请求成本表。
- `Config::network_timeout_ms` 从准入时间扣除决策预算和交付余量。`derive_recovery_cadence → derive_network_timing` 根据健康期限、实际路由和可用额度同时求出心跳与轻量核账周期，再求完整核账间隔。

## 启动与事件

| 入口 | 数据流 | 责任边界 |
| --- | --- | --- |
| Real | `deploy/bin/mm-mkconfig.py` 读取发布包的 `live.json` 和同版 CLI 的交易所证据生成配置，`mm-real-run` 启动进程。CLI 读取批准配置，`daemon::run → run_claimed` | 服务身份、目录占用、引擎绑定 |
| 新建与恢复 | `Engine::create` 或 `resume_with_handback`，恢复涉及 `checkpoint.rs`、`journal::Scan` 和 `RecordReader` | 分段日志校验、状态重放、未决订单交接。保留检查点时由 `Engine::verify_checkpoint_anchor` 验证文件和对应日志位置 |
| 行情与私有流 | `stream::run → daemon::Ingress → Session::{public_decoded_at, private_decoded_at}` | `market.rs`、`private.rs` 解码，接收时刻随事件进入会话 |
| 状态提交 | `Engine::apply → commit_payload`，核心 `State::apply_frame → apply_scoped` | 订单、账户账本和经营账本分别见 `orders.rs`、`ledger.rs`、`operating_ledger.rs` |
| 账户恢复与刷新 | `Driver::tick_with_ingress → Recovery::step / Refresh::step → RecoveryTransport::{account_read, poll_read}` | `service.rs` 的 `AsyncReads` 管理读请求，`reconcile.rs` 核账。普通轻量读取走 WS，失败返回 WS_READ_FAILED。完整对账与看门狗保留独立 REST 读取职责 |

## 学习、决策和执行

- 全簿由 `facts::Book` 维护。深档队列经 `learner/depth_statistics.rs` 累计有效区间时间及价量，发布到 `QueueRemovalEvidence::depth`，供 `depth_rates`、`CandidateDomain::of` 和 `queue_entry` 读取。`learning_window::Assembler` 按深度树、覆盖、代际、自有量上下界缓存一个采样结果。`depth_levels::DepthLevels` 先评分再更新。深度缩短时由 `shorter_depth → shorten → restart_depth_fit` 换窗，拒收帧不会进入原深度的估计。`MarketState::observe_book → flow::Flow` 排列两侧访问次序。
- `State::release_from_facts → sizing::hints → reference::SideDomain::priority → decide::exposure` 形成联合支持。价格响应和 FIFO 使用同一外部成交标记。单笔包保留驱动组，复合包由 `market_events::packet::compose` 合并需求。
- `publication::SharedOrdinary → local::finite_tail → absorption::escape` 验证库存尾部。非单调事件和迟报保留在联合算子内。有限时间传播保留真实日历边界。
- 普通空仓由 `select::optimize_live_quotes → decide::exposure → publication::opening_support → SharedOrdinary::build → opening::Cut::build → LocalScan::read → Selector::read_staged` 直接估值。条件事件经 `opening_race → node_row → RewardEdge` 进入分支效用。失败记录 local_failure 并返回 Unknown，无第二次扫描。持仓和保护由独立的发布表读取路径处理。


1. **学习状态**　`model_lifecycle/host.rs` 启动或恢复学习任务。`Learning::observe → LearnerState::observe`，公开流估计和联合拟合见 `public_learner.rs`、`joint` 下的 fitting、hawkes、online 模块。学习检查点与交易日志分开管理。
2. **模型发布**　从 `ControlSolver::solve` 跟到核心 `control/publication::build`。`ProductionLaw::predict` 提供事件预测。事件生成、状态转移和联合成交见 `control/kernel`。滚动求解由 `publication/rolling::solve` 进入 `uniformize_grid_with`，有限期尾值见 `local::finite_tail`。连接层 `model_lifecycle::tick` 经 `Engine::install_model` 和 `switch_model` 管理发布。
3. **报价决策**　`Session::tick_model` 和 `submit_cut` 交接决策快照。后台从 `State::decide` 进入 `control/select::optimize_live_quotes` 和 `control/decide::decide_over_support`。实盘扫描按提案顺序保留基线和首个优势下界严格为正的候选，覆盖范围随决策记录。结果回到会话后由 `Engine::commit_decision` 提交，`apply_decision` 更新状态。
4. **命令发送**　`Driver::start_dispatch → AsyncDispatch::start`。在 `execution.rs` 查看引擎绑定、意图、发送许可与 `await_attempt`、`send_permitted`，在 `network/command.rs` 查看 `CommandIo::send_validated`。普通写命令走 WS。
5. **结果回流**　`CommandChannel::answer → command_link::response_of → AsyncDispatch::poll`。命令响应、私有订单事件和后续对账分别见 `outcome.rs`、`private.rs`、`reconcile.rs`。查未决责任时需同时追踪三条路径。
6. **退出与接管**　正常退出见 `daemon::exit_before_stop` 与 `Driver::safe_exit`。独立服务 `mm-watchdog-run` 从 Watchdog 进入 `watchdog::run → run_claimed`。这两条路径处理实际订单和账户责任。

## 交易所接入

- 私有流使用 `/private/ws/{listenKey}`，直接解码 `protocol::private::Event`，由 `private::decode` 形成账户与订单证据。续期响应必须返回当前订阅的密钥。
- 公开流走组合订阅，`protocol::market` 处理外层流名和数据。两条流的帧格式各自固定。
- REST 在 `auth::form` 编码后签名。WS 命令在 `network/command.rs` 按参数名排序后签名。两者共享 `auth::hmac_hex`。使用 Ed25519 的会话仍走独立登录流程。
- 完整账户对账中，`reconcile::open_algo_orders` 只接受顶层数组。结构错误会中止本次核账，不能视为没有挂单。

## 运维入口

| CLI 模式 | 查阅位置 |
| --- | --- |
| Status、Control、ClearHalt | `main.rs` 各分支、`status_server.rs`、`control.rs` |
| WsLimits、Query | `main.rs` 查询分支、`Client::prepare_query` 生成请求，`Client::query` 将实际发送的请求与响应一并返回给 CLI |
| WalVerify、WalExposure | `Engine::verify_offline`、日志及敞口读取分支 |
| OperatingReport | `operating_report::run`、核心经营账本 |
| Versions、ValidateExecution | 版本输出和执行配置校验分支 |

## 回调、策略与宏

- `Engine::set_observer` 注册 `model_lifecycle/host.rs` 的 `commit_observer`。引擎按提交顺序传递事件和状态。队列满时，观察线程从 WAL 补读。
- `Driver::check_clock` 调用 `ClockCheck::poll` 和 `start`。准入回调经 `Driver::admit_stream` 持久化请求，工作线程在票据有效期内调用 `measure`。
- `cut_domain` 把当前订单的成交量、剩余量和两侧容量交给 `CandidateDomain::of` 的数量回调。策略分派见 `ReactivePolicy` 的 `Held`、`ReferencePolicy`、`DisposalPolicy` 和 `AbsorbingContinuation` 实现。
- `runlog.rs` 的 `latency_stages!` 同时定义阶段、直方图顺序和日志字段，`segment!` 生成分位数字段。`operating_metrics.rs` 的 `gap_fields!` 按优先级生成缺报原因和买卖两侧的主因、并发原因字段。`daemon.rs` 的 `declare_overload_gap!` 在积压处理分支记录数据缺口。

静态追踪时还需查看 Cargo 功能开关、trait 实现、导入别名、宏、回调和部署脚本。单凭同名调用数或没有直接调用者，无法证明某个函数可删。

# 生产调用链

从 [CLI 分派](../crates/exchange-connectors/src/main.rs) 的 `run_cli` 开始查。下表按数据流列出关键调用和跨线程交接。箭头也包括队列、持久化和异步回执，不能据此推断同步调用栈。连接层路径相对 `crates/exchange-connectors/src`，核心路径相对 `crates/mm-core/src`。

## 首次配置

- `query instruments` 经 `protocol::metadata::compile` 和 `binance_request_load::parse_limits` 生成合约网格、价格带、清算费和额度窗口。运行时核对规则也经过这些函数。
- `ws-limits` 和命令回执共用 `parse_ws_rate_limits`。容量与已用量分开处理，缺少计数的窗口不提供额度抵扣。`initial_costs` 和 `validate_capability_costs` 共用请求成本表。
- `Config::network_timeout_ms` 从准入时间扣除决策预算和交付余量。`derive_recovery_cadence → derive_network_timing` 根据健康期限、实际路由和可用额度同时求出心跳与轻量核账周期，再求完整核账间隔。

## 启动与事件

| 入口 | 数据流 | 责任边界 |
| --- | --- | --- |
| Real | `deploy/bin/mm-mkconfig.py` 读取发布包的 `live.json` 和同版 CLI 的交易所证据生成配置，`mm-service real start mm` 启动进程。CLI 读取批准配置，`daemon::run → run_claimed` | 服务身份、目录占用、引擎绑定 |
| 新建与恢复 | `Engine::create` 或 `resume_with_handback`，恢复涉及 `checkpoint.rs`、`journal::Scan` 和 `RecordReader` | 分段日志校验、状态重放、未决订单交接。保留检查点时由 `Engine::verify_checkpoint_anchor` 验证文件和对应日志位置 |
| 行情与私有流 | `stream::run → daemon::Ingress → Session::{public_decoded_at, private_decoded_at}` | `market.rs`、`private.rs` 解码，接收时刻随事件进入会话 |
| 状态提交 | `Engine::apply → commit_payload`，核心 `State::apply_frame → apply_scoped` | 订单、账户账本和经营账本分别见 `orders.rs`、`ledger.rs`、`operating_ledger.rs` |
| 账户恢复与刷新 | `Driver::tick_with_ingress → Recovery::step / Refresh::step → RecoveryTransport::{account_read, poll_read}` | `service.rs` 的 `AsyncReads` 管理读请求，`reconcile.rs` 核账。普通轻量读取走 WS，失败返回 WS_READ_FAILED。完整对账与看门狗保留独立 REST 读取职责 |

## 学习、决策和执行

1. **行情与学习**　facts::Book 接收深度，State::refresh_market 扣除自身展示并更新 Surface。Event::PublicTrade 更新真实订单的 FIFO 信念及条件服务样本。实际成交只入私有账务。成熟标签由 model_lifecycle/learner/private_calibration.rs 计分。
2. **模型发布**　QuotePublisher 经 State::release_from_facts 生成 SurfaceBinding。ControlSnapshot 绑定实际模型、水位、授权和经济适用窗口。
3. **报价决策**　Session::tick_model → submit_cut → State::decide → control/select::optimize_live_quotes → decide::select → Query::tilted。DesiredState 生成的计划须与候选一致，Engine::commit_decision 复验模型、价格、代际、风险和可达库存。State::decision_fill_forecasts 冻结实际订单的前瞻预测。
4. **命令发送**　`Driver::start_dispatch → AsyncDispatch::start`。在 `execution.rs` 查看引擎绑定、意图、发送许可与 `Driver::revalidate_pending → AsyncDispatch::revalidate`、`send_permitted`，在 `network/command.rs` 查看 `CommandIo::send_validated`。普通写命令走 WS。
5. **结果回流**　`CommandChannel::answer → command_link::response_of → AsyncDispatch::poll`。命令响应、私有订单事件和后续对账分别见 `outcome.rs`、`private.rs`、`reconcile.rs`。查未决责任时需同时追踪三条路径。
6. **退出与接管**　正常退出见 `daemon::exit_before_stop` 与 `Driver::safe_exit`。独立服务 `mm-service watchdog start mm` 从 Watchdog 进入 `watchdog::run → run_claimed`。这两条路径处理实际订单和账户责任。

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
| WalVerify | `Engine::verify_offline`、`Engine::inspect_state`、`State::certified_stop` |
| OperatingReport | `operating_report::run`、核心经营账本 |
| Versions、ValidateExecution | 版本输出和执行配置校验分支 |

## 回调、策略与宏

- `Engine::set_observer` 注册 `model_lifecycle/host.rs` 的 `commit_observer`。引擎按提交顺序传递事件和状态。队列满时，观察线程从 WAL 补读。
- `Driver::check_clock` 调用 `ClockCheck::poll` 和 `start`。准入回调经 `Driver::admit_stream` 持久化请求，工作线程在票据有效期内调用 `measure`。
- `cut_domain` 把当前订单的成交量、剩余量和两侧容量交给 `CandidateDomain::of` 的数量回调。策略分派见 `ReactivePolicy` 的 `Held`、`ReferencePolicy`、`DisposalPolicy` 和 `AbsorbingContinuation` 实现。
- `runlog.rs` 的 `latency_stages!` 同时定义阶段、直方图顺序和日志字段，`segment!` 生成分位数字段。`operating_metrics.rs` 的 `gap_fields!` 按优先级生成缺报原因和买卖两侧的主因、并发原因字段。`daemon.rs` 的 `declare_overload_gap!` 在积压处理分支记录数据缺口。

静态追踪时还需查看 Cargo 功能开关、trait 实现、导入别名、宏、回调和部署脚本。单凭同名调用数或没有直接调用者，无法证明某个函数可删。

## QR-Hawkes 参数交接与排查

- 初始拟合由 `fit_hawkes_batches` 在每个候选的历史记忆上重算似然。单核双通道下，`hawkes/batch/scoring.rs` 累积 13 维联合得分，按完整数据包更新平方根经验 Fisher。跨窗口仅累计得分和信息，记忆和导数分别重建。先投影非负激励和衰减上界，再以实际正则化目标和稳定性认证接受步长。预算中断保留最佳合法点。
- 查看 `public-learner.json` 时，用 `trainer_parameters_sha256` 定位初始拟合，用 `estimated_parameters_sha256` 定位当前递推估计，用 `candidate.parameters_sha256` 定位候选。Wald 距离、自由度与 `estimated_departure` 描述估计相对当前候选的偏离。仅获得前瞻资格时，保留原训练水位，单列 `qualification_only_publications`。旧运行累计数不能由此反推。
- 用 `model_lifecycle.json` 的 `published_hawkes` 与 `installed_hawkes` 比较已交付和已安装版本。模型 SHA 还覆盖执行参数等内容。参数 SHA、训练序号和验证序号分别可查。决策日志的 `hawkes` 来自搜索线程读取的不可变状态。拒绝日志的 `evaluated_hawkes` 为空时，不能认定已运行求解。
- 同基候选复用连续记忆和已识别的条件停留。换基候选优先使用已逐笔递推的观测记忆，核对 Core 成交状态序号、接收时间和记忆基底。新基底从保留的真实成交初始化，绑定已认证的 Core 切面。Trader 复验结清、费用、核账、桥接覆盖、盘口和参数后，以单条 `InstallModel` 记录追平并替换模型及记忆。拒绝时继续保留旧状态。换基后清除旧控制快照，等待匹配新模型的控制发布，通过复验前不能据新模型报价。
- 版本兼容性需单独验收。旧二进制会拒绝已安装模型时的换基记录，也可能拒绝验证水位晚于训练水位的模型。升级前应覆盖完整 WAL 回放、检查点恢复与接管，不能假设旧版可直接读取新版历史。源码变更尚未证明生产资格或前瞻收益。

### Hawkes 冷启动与交付

- 首次可用成交固定观测起点 $t_0$。保留窗口滚动时，递推值继续携带已移出窗口的成交。每个通道和衰减维度按 $h(t)=h_{obs}(t)+m(t_0)\exp[-\beta(t-t_0)]$ 初始化。$m$ 采用次临界模型的平稳条件均值，候选按首个可用特征计算，安装时按 Core 可用特征计算。两次条件可能不同。发布只携带观测分量，避免把均值加两次。
- 起点前的真实轨迹无法从有限后缀唯一确定。平稳均值是建模假设，快速换档时可能存在偏差。记忆、强度和积分强度的绝对误差有不同单位，不能用同一机器精度判断是否可安装。已识别的成交流缺口仍阻止新记忆发布。
- 没有候选或已安装模型时等待市场律。空仓且执行结清时，已交付的模型在最新成交位置、WAL 切点和复核时间仍有效期间等待安装。切点失效、模型安装、基底或执行证据变化可触发重新求解。


## 双侧报价与成交后继承

订单和市场切面 → prepare → reservations / project_prices → service_profile → ServiceProfile::target → prioritize_edge → 双侧局部组合 → prioritize_inherited_queue / promote_cover → 同路径联合估值 → DesiredState::plan_from → 提交复验。持单终点通过 Sample::exit_order 和 Action::survivor 计算存续余量与 FIFO。真实成交由 Session 在入账前取得 State::funded_remainder，入账后通过 resting_risk 复核原代际。该证明只覆盖已有责任。

# 运行、保护与版本交接

本文是操作手册；运行合同见[最终设计15.7–15.8](FINAL_SYSTEM_DESIGN.md)，配置与 CLI 见下文，当前验收见[实施状态](IMPLEMENTATION_STATUS.md)。合成示例用于离线验证，不代表真实账户规则或资金授权。


## 公开只读

```sh
cargo run -p exchange-connectors -- --venue binance --environment live --symbol BTCUSDC query instruments
cargo run -p exchange-connectors -- --venue binance --environment live --symbol BTCUSDC capture --seconds 5 --output /tmp/binance-book.ndjson
cargo run -p exchange-connectors -- --venue binance --symbol BTCUSDC serve --config examples/binance-service.json
```

BTCUSDC 是命令示例。最终交易对必须根据 Binance 真实录制数据选择并冻结。公开模式不加载凭据。检入的 service/shadow 配置使用合成规则、关闭交易能力，不能直接用于实盘。

## 账户与执行边界

Binance 凭据使用 `BINANCE_API_KEY` / `BINANCE_API_SECRET`，通过环境提供，不写入配置、Git 或日志。账户只读与执行需要对应授权，不由公开连接推定。

`execution::Binding` 绑定环境、账户、产品、精确单位、规则和部署身份；ProtocolBinding 的完整生产迁移尚未结束。Session、Driver 与执行仍有内置 Venue 分支，币安协议隔离仍待贯穿这些入口。

查询账户、持仓、活动订单和历史是恢复的不同证据；HTTP ACK 不替代账户终态。发送结果不明保留 UNKNOWN，不自动重发变更。恢复与普通请求共用持久准入和实际请求成本预算。

## 服务配置

`daemon::ConfigFile` 拒绝未知字段，结构以 `crates/exchange-connectors/src/daemon.rs` 为准。

| 配置 | 语义 |
|---|---|
| `binding` / `core` | 一致的市场、单位、规则、风险及请求预算 |
| `core_wal` / `evidence_wal` | 独立路径，事实与原始证据持久化 |
| `stop_file` | 请求停止；是否干净退出以实际撤单、仓位和核账结果为准 |
| `queue_capacity` / `maximum_record_bytes` | 有界队列和单记录容量 |
| `private` | 私有 worker；公开示例为 false |
| `execution` | 可选执行 Driver；应急模式不具有正常报价权限 |
| `control_socket` | 可选本地 owner 接口，不能替代正式发布和执行许可 |
| `model_release` / `model_release_file` | 固定、版本化的模型发布包，需身份、支持域、时限和误差证据；文件形式按路径 + `sha256` 加载，`maximum_bytes` 默认 512 MiB，WAL 只记制品哈希 |
| `reference_symbol` | 可选只读参考品种（如同一标的的 USDT 永续），只供观测 `xdev`；过期（默认 1 s）或断开时 `xdev=na`，不影响交易品种 |
| `decision_shadow` | 公开只读决策影子：装发布包、只读公开行情，在发布包拷贝上算提议写进 runlog `shadow_proposal`；不能与私有流、execution、control_socket 同时出现 |
| `read_only` | 私有只读：`private=true` 且没有 execution、control_socket、decision_shadow；配置校验拒绝任何下单能力 |
| `account_check.key` | 负责人对 API 密钥的记录，只写进 `account-check` 的说明，不作合格依据 |

`examples/binance-demo-execution.json` 是合成 demo 应急示例，`emergency_only=true`，不代表真实账户或完整报价配置。

## 离线工具

- `replay`、`wal-verify`、`wal-checkpoint`、`evidence-report`：证据回放与状态检查。
- `export-training`：经生产 Session/内核导出公开训练数据；不能重建未记录的 apply 时间、私有决策流和 timer tick。
- `calibrate-release`：通过冻结 Plan/Program 和数据拟合、构建发布输入；不能从事实类别或特征轴凭空生成隐藏过程与执行模型。
- `markout-estimate`、`paired-baseline`：离线参考和对照；真实后续公开行情不能证明自有成交。
- `build-release`、`verify-release`：离线构建与核验发布包（`verify-release` 默认从包内 program 与误差输入完整重建并比对哈希）。
- `calibrate-edge-release`、`compare-queue-bounds`、`estimate-action-restriction`、`markout-validate`：双边报价发布包的拟合；Front/Back 队列界（写 `belief_compression` 证据与 unidentified 节点）；动作限制误差；逆向选择估计在后续不相交回放上的复核。两个误差证据文件经 `calibrate-edge-release --declared-error` 读入。
- `sim-replay`：离线闭环回放（设计 2.3、16.4）：币安录制（`--l2` bn、`--market` bnm，解压后）经生产 Session 与内核驱动 `--release`，命令由模拟撮合在重建盘口上执行，回报回到内核；同一财富账户比较发布包、不交易和固定价差，给配对块自助法区间。`--events` 写逐事件行以定位两次运行的首个分歧。不连网、不鉴权。
- `account-check --config`：启动前账户核验（设计 15.7），只读五个请求，读 `BINANCE_API_KEY`/`BINANCE_API_SECRET`，结果打印 JSON 并写进配置的 runlog；账户不合格时退出码非零。
- `model`、`account-economics`、`mm-sim`：无账户网络权限的离线工具。
- 全局参数 `--release FILE --release-sha256 HEX [--release-maximum-bytes N]`：离线读取核心 WAL 的工具（`wal-verify`、`wal-checkpoint`、`replay --wal`）必须先加载 WAL 所装的同一发布文件，因为 WAL 只记它的哈希。

命令参数见 `crates/exchange-connectors/src/main.rs`。

## 部署与凭据

目标部署只有 Binance 单个 USDC 永续市场的做市主进程及真实资金无人值守所需的独立保护进程。当前 deploy 交付三类实例：公开录制影子与公开决策影子（`mm-shadow@`）、没有下单能力的私有只读实例（`mm-readonly@`，负责人步骤与命令见 [deploy/README.md](../deploy/README.md) 的“私有只读”）；不代表实盘主服务/watchdog 已交付。东京影子实测 WAL 增长约 0.75 GB/h（单交易对公开行情加决策影子），磁盘预算按 `mm-preflight.sh --config` 核算。按设计，只读诊断可跟随实时事件或回放数据；正式评分和经济报告使用封口数据。训练、拟合与参考求解在交易进程外完成。主/应急进程使用独立证据与core WAL；authority和部署epoch须一致，owner不同。

生产 Binance 凭据使用 BINANCE_API_KEY/BINANCE_API_SECRET。仅授必要读取/交易权限，不授转账/提现。凭据通过环境注入，不写配置、Git、原始归档或日志。查询费用资格的独立权限不能扩大交易密钥权限。

启动并允许新增风险前须验证账户实际 maker 费率恰为零且仍有效：`account-check` 逐项核验产品、maker 费、One-way、Single-Asset、Isolated、自动追加保证金关闭和密钥权限（`GET /sapi/v1/account/apiRestrictions`，出站白名单唯一的 SAPI 例外），任一项 fail 或 unknown 即不合格。它尚未在真实账户上运行过，见[实施状态](IMPLEMENTATION_STATUS.md)。启动前检查规则/账户/结算币/能力、请求成本与scope、独占预算依据、服务器时间误差、退出权限、发布包来源及有效期。真实资金配置必须由真实账户信息构建；公共service示例不能改一个开关就作为实盘或watchdog配置。

## 启动和恢复

1. 校验身份、schema、不可变发布包及其合约/模型/支持域/证据hash和期限。
2. 检查stop文件不存在、日志路径互不覆盖、磁盘预算与权限，取得唯一authority。
3. 创建新WAL或持锁完整验证原WAL；续写不截断、不修复撕裂尾部。
4. 建立预算基线、连接、私有流锚点及账户/活动单/历史重叠对账。
5. 保护、市场支持、账户事实和模型都有效后才允许新增风险。

恢复使用原始两份WAL与原配置；checkpoint不是账户真相。缺失私有流、迟到费用、UNKNOWN和外部订单必须明确保留，不通过control注入健康绕过。

## 停机和故障

用配置stop_file或受支持管理操作进入受控退出。停止请求锁存 `shutdown_requested`，内核随即撤回已准备但从未发出的报价（不发送）。返回报告中的clean标记及未决/残仓才是退出结果；进程结束、断连接或触发stop都不单独证明已经撤单平仓。

| 情况 | 必须检查的结果 |
|---|---|
| 正常停止 | 新增停止，撤单/减仓受原预算与authority约束，最后核对订单、仓位、UNKNOWN和费用 |
| 退出截止到达 | unclean记录和残余风险保留，保护进程按权限继续处理 |
| 行情/私有流/账户失效 | 新增风险关闭，恢复与保护仍有预算和调度机会 |
| 模型过期/越域/不支持批次 | 真实事实继续落账，模型单独失效，不补零或换另一套策略 |
| 网络超时/丢结果 | 已发送保留UNKNOWN，按证据查询，不按目标重发 |
| 限流/地域拒绝 | 记录分类/冷却，不切换环境或绕过访问限制 |
| WAL/磁盘故障 | 不发未持久准入的新命令；保留原证据；独立应急存储与fencing须事先演练 |
| 主进程失去租约 | 旧owner不得恢复发送；watchdog先取得新term再复制验证证据 |

保护进程仅Cancel/Reduce，不能Post/Amend或扩大资本。它需要私有/执行配置、独立日志、有效预算和可核验reduceOnly能力。禁止用公共示例假装应急可用。

## 存储与升级

WAL单条大小、队列和总日志预算分别配置；到达边界停止新增并按故障流程处理，不靠无界缓冲继续运行。归档只处理封口日志；校验压缩前后内容hash及恢复结果后，才可按留存策略移除本地副本。UNKNOWN、活跃订单和迟到事件仍引用的证据不得提前丢弃。

升级前停止新增、完成账户核对和兼容检查。发布交接绑定二进制/配置/模型/规则/风险/预算/schema版本与hash；运行缓存不进入制品身份。旧版含缓存的制品hash不可假定与修复版兼容，须重新离线构建验证。软件回滚不会回滚订单和资金，禁止重放旧版本后重发历史动作。

每个版本在对应发布记录中保存实际命令、数据来源、过滤/忽略项和非作者审核。真实连接、真实账户执行和经济有效分开验收。

## 执行故障验收矩阵

| 对象 | 注入/反例 | 通过条件 |
|---|---|---|
| 公共行情 | 快照桥接、序列缺口/旧epoch、重复乱序、交叉/容量超限、单侧delta | 整批原子，完整coverage与BBO正确；失效后不报价，不能用ticker/mark补造L2 |
| 观测及时间 | 多事件同帧、越支持域、不同出队延迟、缓存冷热 | 原始receive保持不变，apply/send分别记录；事实不因模型失败丢失；模型锁存可追溯 |
| 私有与账务 | 快照/增量竞态、迟到费用、重复/冲突成交、陌生订单、现金冲突、溢出 | 成交数量先入账，费用未知保留；去重稳定；原子失败，不假造零仓位/零钱 |
| 命令状态 | 旧代际ACK、拒绝改单/撤单、取消期间成交、部分发送、ACK前崩溃 | 事实轴/命令轴分离，UNKNOWN保留全可达敞口，不按目标重发，不误释放原单 |
| 币安协议 | 不支持能力、参数/签名错误、HTTP2xx内业务拒绝、429/418/451/5xx、响应超限 | 对照官方manifest逐项分类；能力不降级，明确拒绝与UNKNOWN区分，不规避限制 |
| 请求预算 | 真实共享作用域、窗口跨界、token补充、保护额度、未知扣费、重启 | 连接/查询/续期/变更统一付费；UNKNOWN不退款；保护优先；独占bootstrap假设可证明 |
| 发送门 | WAL前/后失效、准备到写入过期、fencing term改变、重复代际 | 无持久证据不发送；最终期限/权限重检；旧owner不可再次发变更 |
| 恢复 | 活动单早于history窗口、页数/保留不足、前后账户变化、流重叠缺口 | 独立活动订单+历史/现金/成交覆盖，查询非原子时锁存；not-found不当作未成交 |
| 调度 | 持续行情、慢REST、队列满、私有成交与续期并发 | 单写者不阻塞网络等待；保护/租约/超时有截止服务；丢帧不能静默继续 |
| deadman | 续期UNKNOWN/旧代际/延迟ACK/超时/重启/关闭值 | 不把未确认当有效保护；到期不推定仓位退出或额度释放，继续对账 |
| 风险与模型 | 任意命令前缀、路径内强平、缺费率、未知误差、过期模型/mark | 同一硬风险门；未知不填零；应急不依赖策略预测，新增风险保持锁定 |
| WAL与磁盘 | 短写/fsync失败、撕裂尾/篡改、锁冲突、磁盘满 | 不返回伪durable ACK；拒绝不合法续写；正常新增停止，应急独立存储按预验收路径执行 |
| 独立watchdog | primary挂起/复活、旧lease、复制期间租约变化、应急存储失败 | 新term先fence；有界复制独立WAL；只Cancel/Reduce；主/应急不双报价 |
| 停机与退出 | stop、信号、剩单、部分退出/dust、断网、未知方向 | 停新增、撤单/查询、可确认仓位reduceOnly、最后核账；未解决报unclean和残余风险 |
| 发布与运维 | 错规则/账户/模型、坏配置、错误权限、升级/回滚不兼容 | 启动前拒绝；不重放历史动作；证据/检查点可恢复；密钥不入日志/Git |

故障矩阵须覆盖 币安 adapter、录制回放与模拟执行边界；算法/模拟测试、loopback网络、独立进程与真实交易所分别列结果。真实账户实验需要明确授权，不能由工程任务推定。

## 验收记录格式

每项记录：设计条款、源码SHA、适配器/环境/账户模式、输入fixture及hash、注入点、命令、预期不变量、实际结果、残余风险、审核者。状态使用未开始/实现中/待审核/实测待验收/验收通过，不把“库内测试曾覆盖类似对象”当成生产矩阵通过。

必须运行 fmt、locked all-target clippy、完整 workspace tests、MSRV、rustdoc、release/CLI smoke；依赖变更另审audit。跳过的loopback、缺失独立审核、地区限制和缺账户授权逐项保留。具体历史通过数不作为本清单现行通过数。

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

`execution::Binding` 是唯一执行绑定，负责绑定环境、账户、产品、精确单位、规则和部署身份。活动部署只注册 Binance USD-M adapter；协议相关的成本、错误与字段映射均由 Binance adapter/协议模块拥有。Session、Driver 处理规范化事实和 Core Effects，不选择经济动作。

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
| `model_release` | 固定、版本化的模型发布包，需身份、支持域、时限和误差证据 |

`examples/binance-demo-execution.json` 是合成 demo 应急示例，`emergency_only=true`，不代表真实账户或完整报价配置。

## 离线工具

- `wal-verify --full-replay`：只读地通过同一个 `mm-core` reducer 重放 Core WAL 中的订单生命周期和决策事件，并校验连续 proposal 与检查点；`evidence-report` 单独检查原始行情/私有证据 WAL。两者还没有合并成跨 WAL 的因果 incident timeline。
- `wal-checkpoint`、`evidence-report`、`wal-bench`：证据与状态检查，由 `exchange-offline` 提供。Capture 格式的逐事件 Session 诊断由 `market_replay` 示例提供。
- `export-training`：经生产 Session/内核重放录制行情或证据 WAL 并导出已观测批次；不能从公开行情推断自有订单成交，也不能重建未记录的私有回报、账户初态和 timer tick。
- `mm-sim-replay calibrate-release`：拟合公开录制可观测的 diffusion、mean-reverting/OU、Hawkes 和观测似然目标，输出 `ReleaseBuild` 与报告；公开数据无法标定自有订单延迟，Plan 内手填的延迟样本会被拒绝。
- `mm-sim-replay verify-calibration`：重放冻结的 Plan + Dataset，逐项比较预期 `ReleaseBuild` 和报告；同时重验 dataset 声明的每个源文件长度与 SHA-256。完成这一步后，才把 ReleaseBuild 交给 `exchange-offline build-release`，再由 `verify-release` 检查制品结构/重建。
- `core-model`、`core-kernel`、`mm-sim-replay` 与 `account-economics`：无账户网络权限的离线工具；经济评价二进制由 `mm-sim` 包构建。

校准流水线必须保存输入 Plan、冻结 Dataset、`ReleaseBuild` 和报告。先运行 `verify-calibration` 重建并比较两项输出，再运行 `exchange-offline build-release` 及 `verify-release`。`CalibrationEvidence` 中的 hash 证明可追溯性，不证明数据来自交易所，也不证明拟合参数正确。Plan 未声明的参数沿用模板输入，不能据此宣称完整校准。公开证据没有 own-order ACK/cancel/fill，不可校准队列位置、执行延迟、部分成交或 adverse selection；当前延迟 Plan 里直接提供的样本被拒绝。旧 quote-edge 构造器只在 `offline-tools + test` 下作为执行管线夹具，不是模型入口。设计 §16.3 的完整模型、动作条件财富/转移核、误差证据及时间外验证仍未全部闭合，当前源码和数据尚未证明目标生产发布条件。

连接器 WAL/证据与发布制品检查通过单独构建的 `exchange-offline` 执行（`cargo build --locked --release -p exchange-connectors --features offline-tools --bin exchange-offline`）；录制事件导出、模型校准及账户经济评价由 `mm-sim` 包提供（显式启用 `offline-replay` 构建 `mm-sim-replay`，另构建 `account-economics`）。市场生成、虚拟撮合、假设成交估计和模拟收益工作流已从该 crate 移除。live `exchange-connectors` 不包含研究或模拟命令；参数见 `crates/mm-sim/src/bin/`。

## 部署与凭据

目标部署只有 Binance 单个 USDC 永续市场的做市主进程及真实资金无人值守所需的独立保护进程。当前 deploy 脚本只交付公开只读采集，不代表实盘主服务/watchdog 已交付。按设计，只读诊断可跟随实时事件或回放数据；正式评分和经济报告使用封口数据。训练、拟合与参考求解在交易进程外完成。主/应急进程使用独立证据与core WAL；authority和部署epoch须一致，owner不同。

生产 Binance 凭据使用 BINANCE_API_KEY/BINANCE_API_SECRET。仅授必要读取/交易权限，不授转账/提现。凭据通过环境注入，不写配置、Git、原始归档或日志。查询费用资格的独立权限不能扩大交易密钥权限。

启动并允许新增风险前须验证账户实际 maker 费率恰为零且仍有效；当前自动检查的缺口见[实施状态](IMPLEMENTATION_STATUS.md)。启动前检查规则/账户/结算币/能力、请求成本与scope、独占预算依据、服务器时间误差、退出权限、发布包来源及有效期。真实资金配置必须由真实账户信息构建；公共service示例不能改一个开关就作为实盘或watchdog配置。

## 启动和恢复

1. 校验身份、schema、不可变发布包及其合约/模型/支持域/证据hash和期限。
2. 检查stop文件不存在、日志路径互不覆盖、磁盘预算与权限，取得唯一authority。
3. 创建新WAL或持锁完整验证原WAL；续写不截断、不修复撕裂尾部。
4. 建立预算基线、连接、私有流锚点及账户/活动单/历史重叠对账。
5. 保护、市场支持、账户事实和模型都有效后才允许新增风险。

恢复使用原始两份WAL与原配置；checkpoint不是账户真相。缺失私有流、迟到费用、UNKNOWN和外部订单必须明确保留，不通过control注入健康绕过。

## 停机和故障

用配置stop_file或受支持管理操作进入受控退出。返回报告中的clean标记及未决/残仓才是退出结果；进程结束、断连接或触发stop都不单独证明已经撤单平仓。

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

常规 CI 执行格式检查、生产目标 clippy、一次 workspace 回归及工具离线回归。发布前按涉及的部署入口核验 release 构建和 CLI；修改 rust-version 或兼容性时核验 MSRV。依赖审计按周或手动执行，真实公开连接由操作者手动触发。每次记录实际执行范围和未验证项。

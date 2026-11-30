# 实时系统部署

## 系统清理原则

新路径接管并通过恢复、核账与学习验证后，一并删除退役的实现、旧格式读写器、兼容分支、命令、配置、部署引用、专用测试及操作说明。生产只接受当前格式。释放旧数据前，先核对权威事实、未决义务及消费水位已完整交接。

本项目服务于单人维护、单交易对、双核服务器上的盈利型做市系统。每项复杂度都按三点判断：是否影响真实盈利能力，是否可能造成资金损失、重复下单或无法恢复真实仓位，是否影响模型依据真实数据持续自适应。三项均不受影响的功能应删除或合并。保留最小可靠的权威事实、未决义务、唯一账务入账、学习增量和恢复状态；优先消除重复持久化、重复归档认证、重复诊断、配置与入口。迁移必须先切换并核实实际消费者，不得削弱风险保护或未经授权开启真实交易。历史运行证据保持原样。

本页记录当前 Live 配置、发布和只读查询入口，不是新的数学或授权合同。最终发布、真实账户授权、证据交接和验收以[最终设计](../docs/FINAL_SYSTEM_DESIGN.md) §11–13 为准。

## 发布反馈

当前发布入口完成构建、上传和安装。决策结果、模型身份、资格与拒绝原因通过 Live 实例的只读状态 socket、Runlog 和 Learner 状态文件查看。部署前后的实际验证须按[数学验收](../docs/MATHEMATICAL_ACCEPTANCE.md)及[实现状态](../docs/IMPLEMENTATION_STATUS.md)登记，并绑定源码、二进制、配置、模型和 WAL 水位。此工作树没有可执行的东京观察入口，源码或文档记录不能替代现场证据。

Learner 服务由 `mm-learner@` 单元管理，实际资源占用应在目标机核对对应 cgroup 的 `memory.current`、`memory.peak`、`memory.events` 与 WAL 消费水位。资源预算须依据目标机观测确定。

实例环境文件位于 `/etc/mm/<instance>.env`，权限为 0600。设置 `VENUE=binance`、实例实际的 `SYMBOL` 与 `ENVIRONMENT=live`。Live 账户进程使用 `BINANCE_API_KEY` 和 `BINANCE_API_SECRET`。执行与 watchdog 服务要求单独核验版本授权与处置范围。处理已确认的 WAL 尾部损坏时，恢复操作可指定 `TAIL_POLICY=repair-torn`。

复用同一个目标、工具链和 `--target-dir` 保存已编译依赖。正式构建使用 Cargo `--release`，打包保留 ELF 的行号信息，核验 ABI 后计算最终 SHA。构建秒数和发布二进制字节数记录在 `build-provenance.json`。

Live Execution 使用 `mm-real@` 单元模板、独立启动授权和对应的 `mm-watchdog@` 实例，并拉起同实例的 Learner，停止或重启主单元时联动 Learner。Learner 保留独立的用户、写目录、网络隔离和内存限制。

最终发布包含单写者 Trader、无发送权限的 Learner、独立 watchdog，以及真实查询与只读监控入口。安装器须核验构建 SHA、清单、目标 Linux ABI、配置权限、磁盘空间和服务账户。模型由持续运行的 Learner 实时预热、校准并发布；回放、诊断冻结及离线复算工具不在部署包中。`learner` 进程内运行两个工作器：公共市场 Learner 在检查点提交后写入 `public-committed.json`；控制 Learner 读取该现任候选和从已提交 Core WAL 派生的自身订单学习事件，校准执行律、按证据窗口更新约束影子价格，核对局部续值与处置包络是否覆盖当前经营切面，并在 `learner_directory/control-publication.json` 原子发布模型及适用的 `ControlSnapshot`，状态写在 `control-learner.json`（WAL 水位、市场样本数、执行成交与延迟样本数、已完成证据窗口数、当前乘子、已发布身份和最近拒绝原因）。Trader 每个生命周期 tick 读取发布：模型须绑定当前合同指纹和授权终点 T，快照须绑定已安装模型和授权指纹，安装为 Core 事件 `InstallModel`/`InstallControl` 持久化，实例目录 `model_lifecycle.json` 记录阶段（bootstrapping / warming / active / degraded / recovering）、安装次数、重形成记忆次数和拒绝原因。快照过期或失效时 Trader 继续保护与核账，不用过期快照新增风险。Trader 和 Learner 使用同一版二进制切换，共用 `mm` 组读取发布文件和留存确认 `retention-v3.json`。上线和升级证据见[运行手册](../docs/OPERATIONS.md)及[实现状态](../docs/IMPLEMENTATION_STATUS.md)。

## 当前发布脚本与授权文件

在构建机使用统一入口。SSH 用户需要具备目标安装目录的写权限。下列变量分别指定目标主机、持久构建输出目录和已安装的精确 Rust 版本。

```sh
bash deploy/bin/mm-deploy.sh "$TARGET_HOST" "$BUILD_OUTPUT" --toolchain "$RUST_VERSION"
```

脚本从目标机读取当前发布清单，核验摘要后比较源码提交。工作树须干净。仅文档变化时，构建、上传和安装均跳过。有运行文件变化时，默认将验证后的代码包并排安装，当前服务继续使用原版本。交叉编译时，在同一命令后追加下文的目标和 glibc 参数。

若本次安装需要同时激活，先完成旧发送者隔离、未决命令核账并停止相关服务，然后将 `--switch` 放在输出目录与 `--toolchain` 之间。安装器复核服务状态及单元 cgroup 的残留进程。停止超时时，从 journal 的 shutdown 阶段记录定位主循环、行情 worker、Core 提交或检查点处理，再核清实际进程和状态目录归属。安装器切换当前发布并执行 daemon-reload。Real 实例启动前须取得绑定该发布和配置的启动许可。若已经并排安装，直接通过安装器切换到已核验的版本目录即可。

代码包不携带模型。模型就绪由实时 Learner 发布的版本及 Trader 对当前域的核验确定。

目标机可运行发布包内的 `mm-preflight.sh --required-free-gb N` 核对时钟、磁盘余量、文件描述符、运行时启动及服务用户写入状态目录的能力。`N` 为按检查点写入和消费者积压测量确定的可用空间预算，单位 GiB。持续吞吐、提交延迟和积压在目标机的连续运行窗口测量。

### 当前版本的不可变发布

在与目标服务器 CPU/ABI 相容的 GNU Linux 构建机运行（`VERSION` 必须是已安装并批准的精确 Rust 版本，需同工具链的 `llvm-tools`）：

```sh
deploy/bin/mm-release-build.sh --out /absolute/build-output --toolchain VERSION
# 在构建机执行，记录输出的目标机暂存路径。rsync 统计写入 stderr。
bash deploy/bin/mm-release-upload.sh /absolute/build-output/<sha> TARGET_HOST
# 在目标机使用上一步输出的实际路径：
deploy/bin/mm-release-install.sh --release /var/tmp/mm-upload.XXXXXXXXXX/<sha>
# 人工完成旧 Real 撤单、核账及退出，停止所有 mm units 后：
deploy/bin/mm-release-install.sh --release /var/tmp/mm-upload.XXXXXXXXXX/<sha> --switch
```

macOS 等开发机构建相同 GNU Linux 产物时，先在专用工具目录准备精确 Rust 版本、该版本的目标标准库和 `llvm-tools`、Zig、cargo-zigbuild。无需修改全局默认工具链。显式交叉命令为：

```sh
deploy/bin/mm-release-build.sh --out /absolute/build-output --toolchain VERSION \
  --cross-zig --target x86_64-unknown-linux-gnu --glibc-version 2.39 \
  --target-dir /absolute/linux-target
```

`2.39` 仅是已审计 Ubuntu 24.04 主机的实际 glibc；其他主机须先只读核验，不能把它作为通用默认值。脚本使用 `--locked --offline`，依赖必须已按 Cargo.lock 缓存。构建拒绝未提交或未跟踪源码，构建结束再次核对提交和工作树。`target_triple` 保持标准 Rust triple；Zig 的 glibc 后缀单独记录在 `build-provenance.json`，连同 host、Zig/cargo-zigbuild 版本一起被 manifest 覆盖。`abi.json` 从发布副本中的唯一 ELF 读取 SHA、CPU、动态加载器、全部共享依赖及版本要求，并拒绝超过声明 glibc 上限的符号。

v3 清单仅接受列明的运行文件、systemd 单元、ABI 和构建记录。安装器在锁内核验清单 SHA、文件摘要、可执行权限与 ELF 架构，复核临时副本后原子发布。切换前必须停止相关服务。目标主机依赖、持久状态恢复和实盘决策须在目标机分别验证。

### Execution 启动授权文件

`/etc/mm/<instance>.authorization.json` 必须为 root 或服务用户控制的普通文件，禁止组/其他用户写入。启动器通过同一 no-follow 文件描述符检查权限并限长读取，拒绝重复、缺失或未知授权字段；配置也须为同等权限的普通文件，SHA 与作用域由同一份已读配置字节计算。启动器把已批准 SHA 传给 Rust 的必填 --approved-config-sha256；Rust 对同一 no-follow 描述符读到的字节先核对 SHA，再解析，拒绝启动器检查后的替换。人工批准后填写以下字段；脚本不会生成授权或默认预算：

- `schema` 必须为 `mm-real-adaptive-authorization-v1`，配置必须包含 `model_lifecycle`；`approved_by` 为真实批准者。
- `approved_at`、`expires_at`: 带 UTC offset 的 ISO 8601 时间，启动时必须处于有效区间。
- `config_sha256`、`binary_sha256`: 实际配置和当前 `exchange-connectors` 文件的 SHA-256，升级后重新批准。
- `account_product_access_confirmed` 必须为布尔值 true，由批准者核对账户、所在地及产品准入后填写。
- `scope`: 对象，且仅包含 `venue`、`environment`、`symbol`、`account`、`exit_policy`，全部与环境及配置一致。

Real 配置的 `core.mandate.expires_ns` 明确经营终点 `T`，`core.mandate.disposal_cutoff_ns` 明确终端评价截止 `T_g`，两者为绝对纳秒且 `T ≤ T_g`。终端评价在截止切面保留剩余义务，实际保护发送继续按独立权限和请求时限执行。完整配置哈希绑定这两个时点、资本、损失、方向与退出政策。账户费率和权限由当前账户证据核验。Execution 不自动重启。Learner 单元清除 Live API 凭证。

## 只读状态查询

服务器主进程在后台运行，不需要终端保持打开。SSH 只用于操作、查看和诊断；关闭终端、离开或网络中断，不应停止服务器进程或使订单失去保护。

`exchange-connectors status` 提供只读状态查询。以下命令使用实例环境文件中的 `VENUE`、`SYMBOL` 和 `ENVIRONMENT`。

### 单次状态查询

单次查询，连接实例的只读状态 Socket（`<instance>/status.sock`），打印核心状态快照并立即退出。查看器**只能读**，不获得任何控制权限。

```sh
/opt/mm/current/bin/exchange-connectors \
  --venue "$VENUE" --symbol "$SYMBOL" --environment "$ENVIRONMENT" \
  status --socket /var/lib/mm/binance-BTCUSDC/status.sock
```

输出包含六个固定区域：

| 区域 | 内容 |
|---|---|
| Process | 语义层级（ProcessAlive → FeedsHealthy → ModelSupported → ExecutionAuthorized → SafeToAddRisk；ModelSupported 要求模型无故障、市场未降级、快照已安装且最近决策绑定当前模型与快照，SafeToAddRisk 要求快照资格允许经济动作）、序列号、时钟 |
| Market | Book 有效性、公共数据年龄、健康剩余时间 |
| Model | 模型与控制快照身份、epoch、故障/不可用原因、市场降级原因、快照有效期与资格、当前乘子、最近决策摘要 |
| Trading | 活跃/待处理/未知订单数、持仓、等价现金、标记财富 |
| Risk & Protection | Deadman 武装、暂停原因、恢复问题 |
| Performance | 快照时间及发布后经过的毫秒数 `stale_ms`。 |

### 连续状态查看

交互式只读终端面板按 `--interval-ms` 自动刷新，每次通过新的连接读取快照。输入 `r` 并回车立即请求刷新，输入 `q` 并回车退出查看器。

```sh
/opt/mm/current/bin/exchange-connectors \
  --venue "$VENUE" --symbol "$SYMBOL" --environment "$ENVIRONMENT" \
  status --socket /var/lib/mm/binance-BTCUSDC/status.sock --watch --interval-ms 1000
```

聚合成交的原始单调采样和落盘接收顺序属于不同证据。连续时钟资格缺失或公共覆盖出现缺口时，Trader 标记市场状态降级并停止决策，权威收据仍写入 Core WAL；覆盖恢复后记忆从静止重新形成。适用的初始误差上界随解析记忆衰减并进入首达、成交和价值区间，模型决策依赖这些区间。目标机须核对降级、恢复和覆盖间断。验收口径见[运行手册](../docs/OPERATIONS.md)和[数学验收](../docs/MATHEMATICAL_ACCEPTANCE.md)。

状态 socket 在快照尚未发布时返回 `snapshot_not_ready`。当前监视面板对缺失状态显示解析提示。快照年龄从发布时的单调时钟计算。监视接口的本版现场验证见[实现状态](../docs/IMPLEMENTATION_STATUS.md)。

### 故障记录

在 Runlog 的 `runlog-*.ndjson` 中查看 `category=fault`。按 `wal_seq` 关联同一实例的权威事实、保护动作和恢复结果。记录包含触发原因、时间、模型与快照身份、仓位及未决义务计数和有限数量的内部身份。滚动日志按共用字节预算和时间窗口回收。

`mm-report.py` 汇总保留窗口内的连接、盘口、积压和延迟。窗口内缺失的诊断应按证据未覆盖处理。验证 Core WAL 和检查点锚点时，使用实例参数和配置中的 Core WAL 路径运行：

```sh
/opt/mm/current/bin/exchange-connectors \
  --venue "$VENUE" --symbol "$SYMBOL" --environment "$ENVIRONMENT" \
  wal-verify --wal "$CORE_WAL"
```

## 告警分级

告警通过 `alerts.rs` 已有命令接口发送到本地文件，并按严重度分级：

| 等级 | 示例 | 处理 |
|---|---|---|
| Critical | 未知活动订单且失去核账能力、WAL 不可持久化、独立保护不可用 | 立刻冻结新风险，执行合法保护 |
| High | 私有源断裂、账户费率失效、重启后状态未核对 | 阻止相关风险动作并通知 |
| Warning | 尾延迟持续恶化、CPU Burst 额度不足、存储保留时间趋近下限、事故诊断不完整（`incident_diagnostics`） | 提前告警，安排处理 |
| Info | 发布完成、Real 正常启动 | 不主动刷屏，状态查询可见 |

决策 Unknown 本身不是故障：区间无法给出相对基准的可证排序时保留 Keep。Trader 在公共覆盖缺口后出现 `ModelUnavailable` 并在缺少适用的绝对记忆上界时拒绝模型决策是符合预期的状态；但 Real 持有未决订单且保护机制无法正常运行，必须按风险处理。

[状态恢复与到期处置](../docs/OPERATIONS.md)

Real 的处置授权需区分正常 post-only 报价、主动 reduce-only 与模型失效时的紧急减仓，绑定账户、合约、版本和时限。旧版仅被动处置的授权不能隐式扩大。

## 记忆预热与在线校准运行证据

Public Learner policy 的 `memory_residual_confidence` 声明联合置信水平。模型发布时，Learner 从已验证 Core WAL 重放公开成交以形成精确解析记忆；覆盖恢复事件后从恢复切面重新形成记忆，并只比较该切面之后的成交游标。兼容基底和连续覆盖可复用原残差证据并传播衰减上界。缺失历史的残差界由平稳次临界 Hawkes 主导过程假设与 Markov 联合界自主计算，证据绑定假设参数身份、Core 水位、形成切面、方法、置信水平及逐衰减坐标上界。该统计界以缺失历史由拟合的平稳次临界主导过程覆盖为条件，稳定性证书本身不证明该假设。残差进入强度、成交概率和经济价值区间，排序不能区分时保留 Unknown。历史不可恢复或安装水位与初始化证据不一致时，不授予绝对记忆资格。

Trader 与 Learner 全程并行，后者不持有交易发送权限。监控须记录预热状态、公共与自身订单覆盖、当前模型与快照身份、统计消费水位、已完成证据窗口与乘子、发布年龄、快照资格与拒绝原因。真实订单的尝试、确认延迟、成交和终态进入控制 Learner 的执行律校准；没有 Real 授权时执行律的服务比例与延迟保持未识别区间，经营资格不成立，仅验证公共预测与无发送决策链。校准闭环和重启恢复有效统计是正式发布要求。脚本说明对应当前实现，实机状态见实现状态文档。

## 东京主机新合同验收

使用[分阶段放行](../docs/MATHEMATICAL_ACCEPTANCE.md#分阶段放行)记录实测负载、事件率、延迟分位、积压与资源占用。阶段回执绑定构建、模式、配置、模型和 WAL 水位。Real Identification 与 Real Operating 各自核对有效发送及处置授权，再启用对应阶段。文档中的 CPU 时间估算仅用于制定测量预算。

目标机记录突发及持续输入率、峰值积压、最老未消费事实龄期、WAL 提交与保护发送尾延迟、积压回落时间以及长期 RSS 和磁盘占用。背压下先限速 Learner 和后台任务、完整消费有效事实。增险 Attempt 等待 Core WAL 异步持久回执并在发送前复验。纯撤单复用已持久化的准备记录，减仓保留发送前持久化。预持久化保护计划复用与过载合并仍待接通。同基础资产参考市场特征的前瞻消融与资源占用待目标机取证。

东京 Shadow 运行和新版本现场指标没有当前可执行的部署观察入口。保留的历史证据与当前版本的源码状态分开记录；目标机持续运行、重启恢复和真实账户证据均为 `NotVerified`，见[实现状态](../docs/IMPLEMENTATION_STATUS.md)。联合核代码进度见 [#96](https://github.com/highfreqymjz/binance-usdc-mm/issues/96)。历史吞吐与当前未验收项见[实现状态](../docs/IMPLEMENTATION_STATUS.md#issue-跟踪)。


### Live 实例配置

在全新的实例目录中生成配置。此步骤执行公开规则和已签名的只读查询，完成后输出配置路径。启动服务另需绑定配置和二进制摘要的授权文件。

```bash
mm-mkconfig.py --venue binance --symbol "$SYMBOL" --out "$INSTANCE_DIR" \
  --live-policy "$POLICY" --server-uncertainty-ms "$CLOCK_BOUND_MS" --exclusive-request-scopes
```

策略文件包含 `deployment`、`account`、`account_inception_ms`、`account_product_access_confirmed`、`account_policy`、`capabilities`、`mandate`、`money_decimals`、`quantity_decimals`、`fee_rounding_scale`、`exit_reserve_numerator` 和 `exit_reserve_denominator`。资金、期限、处置时限及经营或识别授权由账户负责人填写。生成器核对账户实际杠杆、逐仓和单向模式，读取账户费率和分档保证金。Trader 恢复时再核对账户、仓位和真实订单。更换交易对使用独立实例目录，并先完成原实例义务交接。

# 实时系统部署

旧版本退出、权威状态交接与数据清理见[迁移清单](../docs/SYSTEM_INVARIANTS.md#5-迁移与交接)。

本页记录当前 Live 配置、发布和只读查询入口，不是新的数学或授权合同。最终发布、真实账户授权、证据交接和验收以[最终设计](../docs/FINAL_SYSTEM_DESIGN.md) 为准。

## 放行与连续经营合同

v1.0 发布源码、数学及权威不变量、#408 第一阶段资格及维护者实际 release 批准在先。不设置单独历史统计或容量研究前置任务；性能在实际生产链验收。前台只读适用的联合反应式价值表、默认直接联合价量枚举（实测必要才有效剪枝）、成交/终态重评；后台同一 Trader 内有界预测/累计现金矩价值发布及最小私有校准。无独立 Learner、回测或策略训练。实测 committed cut→Diff P99 目标≤5ms、可估覆盖、沉默原因、补单、资源；授权经营后真实在簿率、实际净财富；真实经营经济研究只在授权后进行，不要求先证明盈利。保护和 durable Attempt 优先，禁止长时间占核诊断。

## 发布反馈

当前发布入口完成构建、上传和安装。决策结果、模型身份、资格与拒绝原因通过 Live 实例的只读状态 socket、Runlog 和 Trader 进程内学习状态查看。部署前后的实际验证须按[数学验收](../docs/IMPLEMENTATION_STATUS.md#第一阶段生产资格不要求已证明盈利)及[实现状态](../docs/IMPLEMENTATION_STATUS.md)登记，并绑定源码、二进制、配置、模型和 WAL 水位。此工作树没有可执行的东京观察入口，源码或文档记录不能替代现场证据。

学习在 Trader 进程内运行（事件线程增量观察、一个低优先级后台求解线程），没有单独的 Learner 服务。实际资源占用在目标机核对 `mm-real@` 的 cgroup `memory.current`、`memory.peak`、`memory.events`，以及 `model_lifecycle.json` 中的学习开销。资源预算须依据目标机观测确定。

实例环境文件位于 `/etc/mm/<instance>.env`，权限为 0600。设置 `VENUE=binance`、实例实际的 `SYMBOL` 与 `ENVIRONMENT=live`。Live 账户进程使用 `BINANCE_API_KEY` 和 `BINANCE_API_SECRET`。执行与 watchdog 服务要求单独核验版本授权与处置范围。处理已确认的 WAL 尾部损坏时，恢复操作可指定 `TAIL_POLICY=repair-torn`。

复用同一个目标、工具链和 `--target-dir` 保存已编译依赖。正式构建使用 Cargo `--release`，打包保留 ELF 的行号信息，核验 ABI 后计算最终 SHA。构建秒数和发布二进制字节数记录在 `build-provenance.json`。

Live Execution 使用 `mm-real@` 单元模板、独立启动授权和对应的 `mm-watchdog@` 实例。

安装器核验发布摘要、清单、Linux ABI、配置权限、磁盘空间和服务账户。模型安装、撤回和学习统计的持久化见[运行手册](../docs/OPERATIONS.md)。

## 当前发布脚本与授权文件

在构建机使用统一入口。SSH 用户需要具备目标安装目录的写权限。下列变量分别指定目标主机、持久构建输出目录和已安装的精确 Rust 版本。

```sh
bash deploy/bin/mm-deploy.sh deploy "$TARGET_HOST" "$BUILD_OUTPUT" --toolchain "$RUST_VERSION"
```

脚本从目标机读取当前发布清单，核验摘要后比较源码提交。工作树须干净。仅文档变化时，构建、上传和安装均跳过。有运行文件变化时，默认将验证后的代码包并排安装，当前服务继续使用原版本。交叉编译时，在同一命令后追加下文的目标和 glibc 参数。

若本次安装需要同时激活，先完成旧发送者隔离、未决命令核账并停止相关服务，然后将 `--switch` 放在输出目录与 `--toolchain` 之间。安装器复核服务状态及单元 cgroup 的残留进程。停止超时时，从 journal 的 shutdown 阶段记录定位主循环、行情 worker、Core 提交或检查点处理，再核清实际进程和状态目录归属。安装器切换当前发布并执行 daemon-reload。Real 实例启动前须取得绑定该发布和配置的启动许可。若已经并排安装，直接通过安装器切换到已核验的版本目录即可。

代码包不携带模型。模型就绪由 Trader 进程内学习的结果及其对当前域的核验确定。

同一个入口可查询目标机当前发布及该实例的 Trader、Watchdog 状态。状态查询输出服务 cgroup、累计 CPU 时间、当前及峰值内存，以及主进程当前和峰值 RSS（字节）。主进程不存在或不可读时显示 unavailable。经营窗口的 CPU 使用量取同一启动时间的起止读数之差。完成交接、Watchdog 核验及 Real 启动授权后，`start` 交由现有 Real systemd 单元检查授权。`stop` 调用该单元原有的撤单、核账和退出流程，独立 Watchdog 继续按自身权限运行。

```sh
bash deploy/bin/mm-deploy.sh status "$TARGET_HOST" "$INSTANCE"
bash deploy/bin/mm-deploy.sh start "$TARGET_HOST" "$INSTANCE"
bash deploy/bin/mm-deploy.sh stop "$TARGET_HOST" "$INSTANCE"
```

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

Real 配置的 `core.mandate.expires_ns` 明确经营终点 `T`，`core.mandate.disposal_cutoff_ns` 明确终端评价截止 `T_g`，两者为绝对纳秒且 `T ≤ T_g`。终端评价在截止切面保留剩余义务，实际保护发送继续按独立权限和请求时限执行。完整配置哈希绑定这两个时点、资本、损失、方向与退出政策。账户费率和权限由当前账户证据核验。Execution 不自动重启。

## 只读状态查询

服务器主进程在后台运行，不需要终端保持打开。SSH 只用于操作、查看和诊断；关闭终端、离开或网络中断，不应停止服务器进程或使订单失去保护。

`exchange-connectors status` 提供只读状态查询。以下命令使用实例环境文件中的 `VENUE`、`SYMBOL` 和 `ENVIRONMENT`，以及指向实际实例目录的 `INSTANCE_DIR`。
将 `INSTANCE_DIR` 设为对应部署实例目录，例如 `/var/lib/mm/<instance>`。

### 单次状态查询

单次查询，连接实例的只读状态 Socket（`<instance>/status.sock`），打印核心状态快照并立即退出。查看器**只能读**，不获得任何控制权限。

```sh
/opt/mm/current/bin/exchange-connectors \
  --venue "$VENUE" --symbol "$SYMBOL" --environment "$ENVIRONMENT" \
  status --socket "$INSTANCE_DIR/status.sock"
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
  status --socket "$INSTANCE_DIR/status.sock" --watch --interval-ms 1000
```

序列缺口与不连续时钟分别记录。恢复时核对 WAL 水位和受影响的预测覆盖。核账与保护独立进行。见[运行手册](../docs/OPERATIONS.md)。

状态 socket 在快照尚未发布时返回 `snapshot_not_ready`。当前监视面板对缺失状态显示解析提示。快照年龄从发布时的单调时钟计算。监视接口的本版现场验证见[实现状态](../docs/IMPLEMENTATION_STATUS.md)。

### 故障记录

在 Runlog 的 `runlog-*.ndjson` 中查看 `category=fault`。按 `wal_seq` 关联同一实例的权威事实、保护动作和恢复结果。记录包含触发原因、时间、模型与快照身份、仓位及未决义务计数和有限数量的内部身份。Runlog 分两类保留，共用 `maximum_total_bytes` 字节预算。调试类（连接、行情、门、命令、分阶段延迟、决策）写入 `runlog-<启动时间>-*.ndjson`，超过 `debug_window_ms` 即回收。摘要类（进程启动与退出、停机、故障、恢复、WAL 恢复及每窗口一条的 `operating_window` 经营记录）写入 `runlog-summary-*.ndjson`，不按时间回收：每个 UTC 日或写满预算余量的一半换一段，目录超出预算时先删最旧的摘要段。保留时长等于预算除以实际写入速率；需要更长时把配置里的 `runlog.maximum_total_bytes` 调大。

`mm-report.py` 汇总保留窗口内的连接、盘口、积压和延迟。窗口内缺失的诊断应按证据未覆盖处理。验证 Core WAL 和检查点锚点时，使用实例参数和配置中的 Core WAL 路径运行：

```sh
/opt/mm/current/bin/exchange-connectors \
  --venue "$VENUE" --symbol "$SYMBOL" --environment "$ENVIRONMENT" \
  wal-verify --wal "$CORE_WAL"
```

## 故障诊断

停机、故障和保护动作的原因写入服务 stderr（journald）和有界 Runlog，用 `wal_seq` 关联 Core 事实。

状态诊断分别记录 Keep/Wait、无正优势、候选不合法、模型或数据缺口、资源阻塞与保护动作。Control 安装只证明一次生命周期事件。

[状态恢复与到期处置](../docs/OPERATIONS.md)

Real 的处置授权需区分正常 post-only 报价、主动 reduce-only 与模型失效时的紧急减仓，绑定账户、合约、版本和时限。旧版仅被动处置的授权不能隐式扩大。

## 在线学习与经营证据

从 Trader 取得模型身份、消费切面、冻结预测、实际曝光与反馈成熟记录，核验公开条件参数及最小私有执行校准进入后续估值；不维护自身历史策略训练。公共样本与自身订单分别归属，冷启动不设置固定私有成交门。

## 东京主机新合同验收

使用[分阶段放行](../docs/IMPLEMENTATION_STATUS.md#第一阶段生产资格不要求已证明盈利)记录实测负载、事件率、延迟分位、积压与资源占用。阶段回执绑定构建、模式、配置、模型和 WAL 水位。Real Operating 核对有效发送及处置授权后启用。文档中的 CPU 时间估算仅用于制定测量预算。

目标机核对持续及突发输入、CPU 和内存压力、峰值积压、最老未消费事实、WAL 提交、保护发送与续租尾延迟，以及长期 RSS 与磁盘占用。背压时有界后台让位，账务及未决命令持续处理。

发布、控制安装、真实发送和经济效果分别记证。真实运行的版本、水位与未通过项见[实现状态](../docs/IMPLEMENTATION_STATUS.md)。

### Live 实例配置

在全新的实例目录中生成配置。此步骤执行公开规则和已签名的只读查询，完成后输出配置路径。启动服务另需绑定配置和二进制摘要的授权文件。

```bash
mm-mkconfig.py --venue binance --symbol "$SYMBOL" --out "$INSTANCE_DIR" \
  --operate-until "$OPERATE_UNTIL" --dispose-by "$DISPOSE_BY" --exclusive-request-scopes
```

实例自适应，不再需要策略文件：资金只有专用账户权益一种模式（`mandate.operating` 为 `{}`），不配置任何资金、规模或报价参数。生成器自行推导其余字段：部署名与账户标签取实例目录名；`account_policy` 固定为 5 倍杠杆、逐仓、单向、关闭自动追加保证金，并与账户实际读数核对；`capabilities` 为 Binance U 本位的 GTX/改单/撤单/IOC 与 MARKET 只减仓（加载时再按 exchangeInfo 核对）；`money_decimals` 取价格与数量精度之和且不小于 8；`fee_rounding_scale` 为 8；`account_inception_ms` 取生成时刻（新实例只拥有此后自己发出的订单，旧仓位与订单在交接时核清）。账户负责人只给出经营截止 `--operate-until` 与处置截止 `--dispose-by`（带 UTC offset 的 ISO 8601，后者不早于前者）。`--command-key` 声明普通命令 ws-fapi 连接的密钥类型，默认 `hmac`（`{VENUE}_API_KEY`/`{VENUE}_API_SECRET`）；账户已有获授权的 Ed25519 密钥时优先 `ed25519`（`{VENUE}_ED25519_API_KEY` 与 `{VENUE}_ED25519_PRIVATE_KEY_PATH`）。生成器不新建、不变更、不读取任何密钥或密钥文件。生成器在东京主机上先发一次只读的 ws-fapi `session.status`（握手权重 5，请求权重 2），从应答的 `rateLimits` 读出 WebSocket API 的权重窗口写进配置，读不到即拒绝生成；输出打印读到的窗口和这次读取的权重，不打印任何密钥。数量精度从交易所数量步长推导并记录在合约规则中。旧版切换到 v1.0 使用新实例、新目录、新 WAL。放行须核清旧仓位、订单及未结命令。新实例使用专用 SOLUSDC 动态权益授权，沿用已批准的压力情景及保护权限。压力情景和资金覆盖依然计入合法域。旧 WAL 独立留证。同版重启及 Watchdog 接管/交还恢复当前检查点和必要 WAL。生成器核对实际 5 倍杠杆、逐仓、单向模式及关闭自动追加保证金、费率及分档保证金。Trader 再核对账户、仓位和订单。部署步骤见[新实例一次性部署清单](../docs/OPERATIONS.md#新实例一次性部署清单新实例新-wal)。


## 最终交易连接验收
普通 Post/Amend/Cancel 只走长期 ws-fapi；核对账户实际密钥支持、权限、唯一发送者、连接轮换、共享 ORDERS 与实际 IP 权重池、未知命令核账、独立 Watchdog。禁止普通 REST 自动回退重发。支持等价且更快的查询/流优先迁移，其余必要 REST 明列原因。目标机按 OPERATIONS 与最终规范实测；没有发单授权不做真实命令实验。

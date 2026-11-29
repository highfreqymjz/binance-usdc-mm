# 实时系统部署

## 系统清理原则

新路径接管并通过恢复、核账与学习验证后，一并删除退役的实现、旧格式读写器、兼容分支、命令、配置、部署引用、专用测试及操作说明。生产只接受当前格式。释放旧数据前，先核对权威事实、未决义务及消费水位已完整交接。

本项目服务于单人维护、单交易对、双核服务器上的盈利型做市系统。每项复杂度都按三点判断：是否影响真实盈利能力，是否可能造成资金损失、重复下单或无法恢复真实仓位，是否影响模型依据真实数据持续自适应。三项均不受影响的功能应删除或合并。保留最小可靠的权威事实、未决义务、唯一账务入账、学习增量和恢复状态；优先消除重复持久化、重复归档认证、重复诊断、配置与入口。迁移必须先切换并核实实际消费者，不得削弱风险保护或未经授权开启真实交易。历史运行证据保持原样。

本页为当前安装工具与操作接口说明，不是新的数学或授权合同。最终发布、账户 Shadow/Real 隔离、证据交接和验收以[最终设计](../docs/FINAL_SYSTEM_DESIGN.md) §11–13 为准；命令可运行不代表新模型已经实现。下文公共 Shadow 安装路径不具备真实账户资格。

## 每一版如何拿到反馈

1. 切换前写下本版要验证的一个现象及比较口径。例如，给定窗口内完成的决策次数，观察选出非基准动作的次数、Unknown 次数和拒绝次数及其占比。记录旧版 SHA、模型与控制快照身份、时间窗和样本数。
2. 在干净的构建工作树复用上轮的工具链和输出目录。先并排安装可让现役服务继续运行。准备好切换时按下文停止并核账相关服务。使用已启用的 Shadow 实例名，在构建机执行以下命令。macOS 构建机在命令末尾附上下文列出的交叉编译参数。

```sh
bash deploy/bin/mm-deploy.sh "$TARGET_HOST" "$BUILD_OUTPUT" \
  --switch --check-shadow "$INSTANCE" --toolchain "$RUST_VERSION"
```

3. 脚本核验远端发布身份，使用现有构建缓存、差量上传和不可变安装。切换后通过只读状态 socket 验证实例进程身份和启动阶段。稳态观测使用独立的观察窗口。SSH 用户需要读取该 socket 及其进程的 /proc 身份。脚本核对清单与 ELF 的 SHA-256，确认 socket 对端正在运行所选 ELF 并属于 Shadow 单元的 cgroup，在本地 BUILD_OUTPUT/checks/HOST/INSTANCE 下逐次保存 JSON。运行文件和工具链均相同时跳过重新安装，仍执行观察。未启用或已停止的实例需按正常流程启动。
4. 先读 result、reason 和 first_sequence/last_sequence。水位停滞或输入不完整时查本次 Shadow journal。模型未就绪时查 `control.model_fault`、`control.model_unavailable`、`control.market_degraded`，以及 Learner 状态目录中的 `control-learner.json` 和实例目录中的 `model_lifecycle.json`。`control.control_sha256` 为 null 表示 Trader 尚未安装控制快照；`control.control_continuation_evidence_sha256` 标识当前局部续值，`control.control_eligibility` 记录统计适用域、经营预算与独立风险资格。`halt_reasons` 用于定位保护原因。observed_progress 要求同一运行进程的事实水位推进、观察窗口内无入口丢弃、末次盘口有效且模型可用；`--require-control` 另要求已安装当前有效的局部续值证据。公共 Shadow 缺少官方费率时，决策以 `decision_refused` 计数。安装成功后观察失败会返回非零，并保留已经采集的指标。安装器若在切换过程中失败，部署脚本仍尝试保存所选发布的观察报告，并保留安装错误状态。
5. 读取同一状态发布窗口的 `metrics`：处理及丢弃的记录数、完成的决策数、选出非基准动作的决策数、Unknown 决策数、决策拒绝数、接收积压延迟采样，以及以完成决策为分母的 `chosen_ratio`、`unknown_ratio` 和以全部决策尝试为分母的 `refusal_ratio`。零分母显示为 JSON null。经营期利润率由 `operating-report` 按两处核账切面给出。报告按交易所标记统计 Maker 成交，合格 Maker 成交率仍待双边归因。用 `--compare` 传入同一实例、同一窗口长度和相同指标口径的上一份 JSON。用 `--require-decision` 要求窗口内至少完成一次决策。

6. 报告的 `last_decision` 记录决策时的状态序号、时钟、复核期限、选择及原因、候选数、发送授权、命令数与识别单标记。`age_at_snapshot_ns` 和 `review_due_at_snapshot` 使用状态快照的单调时钟。有界日志的 `decision_taken` 记录模型与切面身份、所选动作的价值与分数、基准分数，以及评价和遗漏的候选数。`decision_refused` 记录拒绝原因。诊断载荷超限时标记 `diagnostic_oversize`。若 `metrics.runlog_dropped_records` 大于零，用 `metrics.decisions` 读取完成的决策总数。
7. 在构建机对比两次部署保存的 JSON。先读两轮各自的观察结果和失败原因，再看入口丢弃、每秒决策数、三项比例的差值及两轮的模型/快照身份。两次报告须属于同一实例、同一观察窗口长度和同一指标口径。一轮在采集指标前失败时仍可对照两轮结论，无法计算的差值显示为 `null`。

```sh
python3 -I deploy/bin/mm-check-shadow.py --compare-reports "$PREVIOUS_REPORT" "$CURRENT_REPORT"
# 在构建机执行，实例名按实际值替换。目标机无需源码 checkout。
ssh "$TARGET_HOST" 'python3 -I - binance-BTCUSDC --seconds 60' < deploy/bin/mm-check-shadow.py
# 在目标机查看对应时间窗；替换实例和开始时间。
journalctl -u "mm-shadow@${INSTANCE}" -u "mm-learner@${INSTANCE}" --since "$START_TIME"
```

公共 Shadow 首装使用 `mm-mkconfig.py --policy` 指定经营和资源策略，`--out` 指定空实例目录。策略的顶层字段为 `deployment`、`account`、`account_policy`、`exit_reserve_numerator`、`exit_reserve_denominator`、`money_decimals`、`core` 和 `runtime`。`core` 提供经营授权、请求预算和安全策略，`runtime` 提供进程与存储预算。WebSocket 使用经营方显式声明的本地限流窗。公共 Shadow 可在 `core.mandate.operating` 给出经营授权（最终设计 §7.2、§9、§14.1）：利润率底线 `minimum_profit_rate`、运行风险率上限、请求率上限、资本占用上限、损失触及概率上限 `maximum_loss_touch_probability`、各约束影子价格步长与初始约束影子价格、证据窗口长度与最少成交数、复核时长和允许连续未达底线的窗口数。约束影子价格更新为尺度归一化反馈（§9）：另给出各约束影子价格上限 `*_multiplier_cap`、单窗口最大步长 `maximum_multiplier_step` 和信号噪声下界 `signal_noise_floor`，初始约束影子价格不得超过上限。利润率用结算币/秒，运行风险率用结算币²/秒，请求率用次数/秒，资本占用用结算币。配置量按这些物理单位解释，不随 `money_decimals` 换算。缺少 `operating` 时 Learner 只发布模型，Trader 只能保护和识别。模型生命周期与公共学习合同由首装程序生成。Shadow 评价终点为首装后 24 小时，仅用于无发送的有限期计算。规则刷新保留合同、时间原点和已有评价终点，并校验结算与数量精度。控制快照的续值证据与当前限制见[配置及证据](../docs/CONFIG_AND_EVIDENCE_TRUTH.md)。

生成器通过同目录下的 `exchange-connectors query instruments` 获取实际交易规则和 REST 请求窗，记录响应 SHA-256，再用 `shadow --validate-only` 校验临时配置。校验通过后才原子发布。公共手续费为 null，保证金档位为空；涉及账户保证金的计算需要真实档位。已有实例在核对 WAL 绑定后使用 `--replace`。源码目录运行时可用 `--bin` 指定二进制。

2 vCPU、约 1.9 GiB 主机的 Learner 单元初始预算为 `MemoryHigh=512M`、`MemoryMax=600M`，包含其子进程。部署后用 `systemctl show mm-learner@实例名 -p MemoryCurrent -p MemoryHigh -p MemoryMax -p ControlGroup` 核对实际生效值。在相应 cgroup 的 `memory.events` 中检查 high、max 和 oom_kill 的增量，同时确认 Learner 消费水位仍在推进。预算调整依据目标机实测。

实例环境文件位于 `/etc/mm/<instance>.env`，权限为 0600。设置 `VENUE=binance`、实例实际的 `SYMBOL` 与 `ENVIRONMENT`。公共 Shadow 不配置交易密钥。Live 账户进程使用 `BINANCE_API_KEY` 和 `BINANCE_API_SECRET`。Demo 使用 `BINANCE_DEMO_API_KEY` 和 `BINANCE_DEMO_API_SECRET`。执行与 watchdog 服务要求在实例环境文件中显式设置 `ENVIRONMENT=live` 或 `ENVIRONMENT=demo`。单独核验版本授权与处置范围。处理已确认的 WAL 尾部损坏时，恢复操作可指定 `TAIL_POLICY=repair-torn`。

复用同一个目标、工具链和 `--target-dir` 保存已编译依赖。正式构建使用 Cargo `--release`，打包保留 ELF 的行号信息，核验 ABI 后计算最终 SHA。构建秒数和发布二进制字节数记录在 `build-provenance.json`。

启动或停止 Live Shadow 时使用 `systemctl start/stop mm-shadow@实例名`。Demo Execution 和 Live Execution 使用同一个 `mm-real@` 单元模板，各自使用独立授权和 `mm-watchdog@` 实例。两者都拉起同实例的 Learner，停止或重启主单元时联动 Learner。Learner 保留独立的用户、写目录、网络隔离和内存限制。

最终发布包含单写者 Trader、无发送权限的 Learner、独立 watchdog，以及真实查询与只读监控入口。安装器须核验构建 SHA、清单、目标 Linux ABI、配置权限、磁盘空间和服务账户。模型由持续运行的 Learner 实时预热、校准并发布；回放、诊断冻结及离线复算工具不在部署包中。`learner` 进程内运行两个工作器：公共市场 Learner 在检查点提交后写入 `public-committed.json`；控制 Learner 读取该现任候选和 从已提交 Core WAL 派生的自身订单学习事件，校准执行律、按证据窗口更新约束影子价格，核对局部续值与处置包络是否覆盖当前经营切面，并在 `learner_directory/control-publication.json` 原子发布模型及适用的 `ControlSnapshot`，状态写在 `control-learner.json`（WAL 水位、市场样本数、执行成交与延迟样本数、已完成证据窗口数、当前乘子、已发布身份和最近拒绝原因）。Trader 每个生命周期 tick 读取发布：模型须绑定当前合同指纹和授权终点 T，快照须绑定已安装模型和授权指纹，安装为 Core 事件 `InstallModel`/`InstallControl` 持久化，实例目录 `model_lifecycle.json` 记录阶段（bootstrapping / warming / active / degraded / recovering）、安装次数、重形成记忆次数和拒绝原因。快照过期或失效时 Trader 继续保护与核账，不用过期快照新增风险。Trader 和 Learner 使用同一版二进制切换，共用 `mm` 组读取发布文件和留存确认 `retention-v3.json`。上线和升级证据见[运行手册](../docs/OPERATIONS.md)及[实现状态](../docs/IMPLEMENTATION_STATUS.md)。

Shadow 使用独立实例目录，关闭命令传输并清除交易密钥。Real 独立核对授权文件的配置/二进制 SHA、账户、标的、期限和处置范围。授权文件位于 /etc/mm/<instance>.authorization.json，禁止组或其他用户写入。切换发布前先撤险、核账、确认残仓交接并停止旧服务。Trader 和 Learner 分配独立资源与权限，确认 Learner OOM 后 Trader 继续处理事实与保护。启动先恢复有效参数、统计、水位和待成熟真实订单标签，再对缺失或失效部分进行实时预热；模型就绪由证据与动作资格判定，而非固定时长。

## Demo Execution 首装

为 Demo 选择独立实例名、部署标识和官方 Demo 账户。首装策略包含 `mode`、`deployment`、`account`、`account_inception_ms`、`account_policy`、`maintenance`、`money_decimals`、`quantity_decimals`、`exit_reserve_numerator`、`exit_reserve_denominator`、`capabilities` 和 `mandate`。如已有经核对的账户费率，可提供 `fee_schedule`。策略中的金额、手数和保证金档位采用明确审定的原子精度。生成器拒绝精度与 Demo 规则不符的策略。

`mode=diagnostic` 使用识别授权的预算和复核范围收集真实执行证据。`mode=economic` 使用经营授权并通过现有统计、资金、风险和退出资格门。每个 Demo 实例的一次启动只接受其中一类授权，完整模板也采用这一规则。两种模式均需独立运行授权、未来的经营终点和明确的处置截止。

```sh
/opt/mm/current/bin/mm-mkconfig.py --venue binance --symbol "$SYMBOL" \
  --demo-policy "$DEMO_POLICY" --out "/var/lib/mm/$DEMO_INSTANCE" \
  --server-uncertainty-ms "$DEMO_CLOCK_BOUND_MS" --exclusive-request-scopes
```

生成器读取 Demo `exchangeInfo`，生成合约的交易所字段和请求窗，以及用于单实例的恢复、WAL、公共学习与 Learner 配置。运行时校验生成的请求负载和恢复时序。公共学习从本实例的新时间原点开始，经营期限沿用审定的 Demo 授权。已有审定的完整执行配置也可通过 `--demo-execution-template` 首装。

在目标 Linux 主机上，以可写入该空实例目录且具有正确文件组的服务账户运行生成器。Trader 状态在 `/var/lib/mm/<instance>`，Learner 状态在 `/var/lib/mm-learner/<instance>`，应使用从未运行过的实例目录。生成器离线校验最终配置并原子写入 `config.json`。完成后，按下节为该配置字节和当前发布二进制签署授权，将该实例的环境及凭证写入其独立文件。启动已授权的 Trader，首份 WAL 可读后启动对应的独立 watchdog。正常增险需要 watchdog 就绪和其他现有风险门通过。

Demo 的回执、核账与恢复可用于验收执行链路。Demo 的成交、模型发布和经营报告只归属于 Demo。目标双核主机可先完成 Live Shadow 的观测和停机，再运行 Demo。

## 当前发布脚本与授权文件

在构建机使用统一入口。SSH 用户需要具备目标安装目录的写权限。下列变量分别指定目标主机、持久构建输出目录和已安装的精确 Rust 版本。

```sh
bash deploy/bin/mm-deploy.sh "$TARGET_HOST" "$BUILD_OUTPUT" --toolchain "$RUST_VERSION"
```

脚本从目标机读取当前发布清单，核验摘要后比较源码提交。工作树须干净。仅文档变化时，构建、上传和安装均跳过。有运行文件变化时，默认将验证后的代码包并排安装，当前服务继续使用原版本。交叉编译时，在同一命令后追加下文的目标和 glibc 参数。

若本次安装需要同时激活，先完成旧发送者隔离、未决命令核账并停止相关服务，然后将 `--switch` 放在输出目录与 `--toolchain` 之间。安装器复核服务状态及单元 cgroup 的残留进程。停止超时时，从 journal 的 shutdown 阶段记录定位主循环、行情 worker、Core 提交或检查点处理，再核清实际进程和状态目录归属。安装器执行 daemon-reload，先启动已启用的 Shadow 实例，再启动与这些实例同名且已启用的 Learner，并逐个核对 active。自动生命周期实例应启用同名 Shadow 和 Learner 单元。若已经并排安装，直接通过安装器切换到已核验的版本目录即可。

代码包不携带模型。模型就绪由实时 Learner 发布的版本及 Trader 对当前域的核验确定。

目标机可运行发布包内的 `mm-preflight.sh --required-free-gb N` 核对时钟、磁盘余量、文件描述符、运行时启动及服务用户写入状态目录的能力。`N` 为按检查点写入和消费者积压测量确定的可用空间预算，单位 GiB。持续吞吐、提交延迟和积压在真实 Shadow 验收窗口测量。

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

v2 清单仅接受列明的运行文件、systemd 单元、ABI 和构建记录。安装器在锁内核验清单 SHA、文件摘要、可执行权限与 ELF 架构，复核临时副本后原子发布。切换前必须停止相关服务。目标主机依赖、持久状态恢复和 Shadow 决策须在目标机分别验证。

### Execution 启动授权文件

`/etc/mm/<instance>.authorization.json` 必须为 root 或服务用户控制的普通文件，禁止组/其他用户写入。启动器通过同一 no-follow 文件描述符检查权限并限长读取，拒绝重复、缺失或未知授权字段；配置也须为同等权限的普通文件，SHA 与作用域由同一份已读配置字节计算。启动器把已批准 SHA 传给 Rust 的必填 --approved-config-sha256；Rust 对同一 no-follow 描述符读到的字节先核对 SHA，再解析，拒绝启动器检查后的替换。人工批准后填写以下字段；脚本不会生成授权或默认预算：

- `schema` 必须为 `mm-real-adaptive-authorization-v1`，配置必须包含 `model_lifecycle`；`approved_by` 为真实批准者。
- `approved_at`、`expires_at`: 带 UTC offset 的 ISO 8601 时间，启动时必须处于有效区间。
- `config_sha256`、`binary_sha256`: 实际配置和当前 `exchange-connectors` 文件的 SHA-256，升级后重新批准。
- `scope`: 对象，且仅包含 `venue`、`environment`、`symbol`、`account`、`exit_policy`，全部与环境及配置一致。

Real 配置的 `core.mandate.expires_ns` 明确经营终点 `T`，`core.mandate.disposal_cutoff_ns` 明确终端评价截止 `T_g`，两者为绝对纳秒且 `T ≤ T_g`。终端评价在截止切面保留剩余义务，实际保护发送继续按独立权限和请求时限执行。完整配置哈希绑定这两个时点、资本、损失、方向与退出政策。账户费率和权限由当前账户证据核验。Execution 不自动重启。Shadow 与 Learner 单元清除 Live 和 Demo 两组凭证。

## 只读状态查询

服务器主进程在后台运行，不需要终端保持打开。SSH 只用于操作、查看和诊断；关闭终端、离开或网络中断，不应停止服务器进程或使订单失去保护。

`exchange-connectors status` 提供只读状态查询。以下命令使用实例环境文件中的 `VENUE`、`SYMBOL` 和 `ENVIRONMENT`。

### 单次状态查询

单次查询，连接实例的只读状态 Socket（`<instance>/status.sock`），打印核心状态快照并立即退出。查看器**只能读**，不获得任何控制权限；Shadow 仅开放 status.sock，不开放 control.sock。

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
| Info | 发布完成、Shadow 正常启动 | 不主动刷屏，状态查询可见 |

决策 Unknown 本身不是故障：区间无法给出相对基准的可证排序时保留 Keep。Shadow 在公共覆盖缺口后出现 `ModelUnavailable` 并在缺少适用的绝对记忆上界时拒绝模型决策是符合预期的状态；但 Real 持有未决订单且保护机制无法正常运行，必须按风险处理。

[状态恢复与到期处置](../docs/OPERATIONS.md)

Real 的处置授权需区分正常 post-only 报价、主动 reduce-only 与模型失效时的紧急减仓，绑定账户、合约、版本和时限。旧版仅被动处置的授权不能隐式扩大。

## 记忆预热与在线校准运行证据

Public Learner policy 的 `memory_residual_confidence` 声明联合置信水平。模型发布时，Learner 从已验证 Core WAL 重放公开成交以形成精确解析记忆；覆盖恢复事件后从恢复切面重新形成记忆，并只比较该切面之后的成交游标。兼容基底和连续覆盖可复用原残差证据并传播衰减上界。缺失历史的残差界由平稳次临界 Hawkes 主导过程假设与 Markov 联合界自主计算，证据绑定假设参数身份、Core 水位、形成切面、方法、置信水平及逐衰减坐标上界。该统计界以缺失历史由拟合的平稳次临界主导过程覆盖为条件，稳定性证书本身不证明该假设。残差进入强度、成交概率和经济价值区间，排序不能区分时保留 Unknown。历史不可恢复或安装水位与初始化证据不一致时，不授予绝对记忆资格。

Trader 与 Learner 全程并行，后者不持有交易发送权限。监控须记录预热状态、公共与自身订单覆盖、当前模型与快照身份、统计消费水位、已完成证据窗口与乘子、发布年龄、快照资格与拒绝原因。真实订单的尝试、确认延迟、成交和终态进入控制 Learner 的执行律校准；没有 Real 授权时执行律的服务比例与延迟保持未识别区间，经营资格不成立，仅验证公共预测与无发送决策链。校准闭环和重启恢复有效统计是正式发布要求。脚本说明对应当前实现，实机状态见实现状态文档。

## 东京主机新合同验收

使用[分阶段放行](../docs/MATHEMATICAL_ACCEPTANCE.md#分阶段放行)记录实测负载、事件率、延迟分位、积压与资源占用。阶段回执绑定构建、模式、配置、模型和 WAL 水位。Real Identification 与 Real Operating 各自核对有效发送及处置授权，再启用对应阶段。文档中的 CPU 时间估算仅用于制定测量预算。

目标机记录突发及持续输入率、峰值积压、最老未消费事实龄期、WAL 提交与保护发送尾延迟、积压回落时间以及长期 RSS 和磁盘占用。背压下先限速 Learner 和后台任务、完整消费有效事实。增险 Attempt 等待 Core WAL 异步持久回执并在发送前复验。纯撤单复用已持久化的准备记录，减仓保留发送前持久化。预持久化保护计划复用与过载合并仍待接通。BTCUSDT 参考特征的前瞻消融与资源占用待目标机取证。

每次 Shadow 绑定干净源码 SHA、二进制与配置摘要、模型与控制快照身份、启动和结束水位。按同一连续窗口记录输入及消费速率、积压趋势、CPU/steal、RSS、磁盘、端到端延迟分位数、完成决策数及选出动作/Unknown/拒绝的比例、快照资格四项、Learner 发布耗时与发布年龄。核对发送计数为零。另行记录重启后安装的模型与快照、未决命令与学习水位。当前发布分支的东京持续运行、重启恢复和真实账户证据分别按冻结的运行身份登记，状态见[实现状态](../docs/IMPLEMENTATION_STATUS.md)。现场证据按 [#238](https://github.com/highfreqymjz/binance-usdc-mm/issues/238) 跟踪，联合核代码进度见 [#96](https://github.com/highfreqymjz/binance-usdc-mm/issues/96)。历史吞吐与当前未验收项见[实现状态](../docs/IMPLEMENTATION_STATUS.md#issue-跟踪)。

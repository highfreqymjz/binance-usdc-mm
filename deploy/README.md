# 实时系统部署

旧版本退出、权威状态交接与数据清理见[迁移清单](../docs/SYSTEM_INVARIANTS.md#5-迁移与交接)。

本页记录当前 Live 配置、发布和只读查询入口，不是新的数学或授权合同。最终发布、真实账户授权、证据交接和验收以[最终设计](../docs/FINAL_SYSTEM_DESIGN.md) 为准。

## 放行与连续经营合同

v1.0 发布源码、数学及权威不变量、#408 第一阶段资格及维护者实际 release 批准在先。不设置单独历史统计或容量研究前置任务；性能在实际生产链验收。前台只读适用的联合反应式价值表、默认直接联合价量枚举（实测必要才有效剪枝）、成交/终态重评；后台同一 Trader 内有界预测/累计现金矩价值发布及最小私有校准。无独立 Learner、回测或策略训练。实测 committed cut→Diff 各分位数、可估覆盖、沉默原因、补单、资源；授权经营后真实在簿率、实际净财富；真实经营经济研究只在授权后进行，不要求先证明盈利。保护和 durable Attempt 优先，禁止长时间占核诊断。

## 行情连接额度交接

同一实例升级保留 WAL 和配置。只有确实需要重建账户才用 `retire`。两条路径均要求部署持续独占配置声明的请求范围，出口 IP 和限额范围必须保持一致。行情和用户数据流共享本地连接池，交易通道 ws-fapi 的握手单独计入其 REQUEST_WEIGHT。

`retire` 用已安装程序从同一份核清的账本导出链头、连接窗口和冷却状态，先持久化到实例目录旁的 `.stream-cut.json`，再归档旧目录。旧程序不能导出时停止归档。新配置按窗口继承 observed + attempted + reserved，全部记为已用，不转移旧请求 ID。配置持久化后，交接凭据存入新目录的 `stream-predecessor.json`。重启只恢复 WAL。没有前序证据的首次安装仍需等未知窗口结束。

连接额度属于出口 IP，不属于合约，所以前序实例可以是另一个交易对。干净停机、链头、连接池、限额和窗口的检查不变。前序交易对记在 `stream-predecessor.json` 的 `instrument`，以及写入部署日志的建账结果 `predecessor` 中。

例：窗口容量 300，已观察 296，已尝试 2，预留 1，可用 1。公开流需两条连接，不能只建立第一条。跨窗口尝试在所有可能窗口保留扣计。公开流还要有快照额度，私有流还要有 listen key 额度。每次实际发送仍逐笔申请许可。

## 更换交易对

一个实例只交易建账时的合约，换合约必须新建账户账本。严格按以下顺序执行，前一步未成功不做下一步。

1. `bash deploy/bin/mm-deploy.sh stop tokyo`，直到确认平仓并核清。
2. `bash deploy/bin/mm-deploy.sh retire tokyo`，归档旧实例并导出连接额度。
3. 在目标机把 `/etc/mm/mm.env` 的 `SYMBOL` 改为新合约，其他行不动。同时把 `deploy/live.json` 的 `symbol` 改为同一合约并提交到 main。`live.json` 提前改动会使旧实例的 `upgrade-watchdog` 被拒绝。
4. 维护者本人在交易所把新合约设为逐仓、5 倍杠杆，关闭自动追加保证金，保持单向持仓，并确认显示结果。程序只读取核对，不会代为设置。
5. `bash deploy/bin/mm-deploy.sh start tokyo`。

`stop`、`retire` 和 Watchdog 从实例自己的 `config.json` 读取交易对，提前改了 `mm.env` 也不影响旧实例的停机、保护和归档（Watchdog 部分须待包含此行为的发布安装后生效）。旧实例仍在时，`start` 发现 `mm.env` 与它的交易对不同就拒绝，不做任何切换。

第 4 步未完成时 `start` 拒绝建账，不会发单，但会留下空的 `/var/lib/mm/mm`，此后的 `start` 会报告 `missing config on an existing instance`。设置好后先用 `sudo rmdir /var/lib/mm/mm` 移除这个空目录（非空时 `rmdir` 会拒绝，须先核查内容），再重新 `start`。

## 发布反馈

当前发布入口完成构建、上传和安装。决策结果、模型身份、资格与拒绝原因通过 Live 实例的只读状态 socket、Runlog 和 Trader 进程内学习状态查看。部署前后的实际验证须按[数学验收](../docs/IMPLEMENTATION_STATUS.md#生产流水线与证据分级)及[实现状态](../docs/IMPLEMENTATION_STATUS.md)登记，并绑定源码、二进制、配置、模型和 WAL 水位。同版状态查询见下文，现场证据必须绑定实际版本。

学习在 Trader 进程内运行（事件线程增量观察、一个低优先级后台求解线程），没有单独的 Learner 服务。实际资源占用在目标机核对 `mm-real@` 的 cgroup `memory.current`、`memory.peak`、`memory.events`，以及 `model_lifecycle.json` 中的学习开销。资源预算须依据目标机观测确定。

## 停旧程序，启动新程序

在本地仓库根目录执行。只有停机成功才继续启动，`tokyo` 是 SSH 主机别名。

```bash
bash deploy/bin/mm-deploy.sh stop tokyo &&
bash deploy/bin/mm-deploy.sh start tokyo
```

查看状态用 `bash deploy/bin/mm-deploy.sh status tokyo`。首次准备空主机才需要 `bash deploy/bin/mm-deploy.sh install tokyo`。

- 首次安装只准备系统账户和目录。安装后在目标机准备 `/etc/mm/mm.env`，属主和组为 `mm:mm`，权限为 `0600`。使用普通 KEY=VALUE 行，设置 `VENUE=binance`、`SYMBOL=ETHUSDC`、`ENVIRONMENT=live` 和账户凭据。REST 使用 `BINANCE_API_KEY`、`BINANCE_API_SECRET`。使用 Ed25519 会话时按签名配置提供 `BINANCE_ED25519_API_KEY` 和 `BINANCE_ED25519_PRIVATE_KEY_PATH`。密钥留在主机上。
- `start` 根据目标机环境构建本地干净提交，上传并安装程序和两个 systemd 单元，随后启动实盘。仍有运行进程或未完成交还时拒绝启动。首次启动读取交易所信息和包内 `live.json`，生成实例配置。恢复时沿用配置和账本。替换单元和 current 前，候选程序以 mm 身份离线校验配置并只读检查主账本。缺少原发送者身份或源码提交变化时，必须有账本末端的结清证明。尾部处理策略由配置确定。仅空目录初始化会获得一次性建账标记，启动器在建账前消耗标记。启动中断后若主 WAL 与标记均缺失，须核实初始化和历史证据，禁止手工补标记。
- `status` 展示已安装 Git SHA 和发布目录（`installed_release`）、服务、本次运行最近快照的年龄、交易授权、保护、账户、学习、报价和延迟。每个单元另列 cgroup 内全部进程及其实际可执行文件（`processes`）和由此得出的发布目录（`running_release`）：进程启动后不随 `current` 变化，两者不一致时输出 `RELEASE MISMATCH`。`takeover` 一行列出应急账本、未完成交还和待消费交还标记是否存在，接管未交还时输出 `TAKEOVER UNFINISHED`。快照有独立水位。缺测值保留为空，历史快照不能证明当前交易资格。报价下界使用效用单位，财富变动包含估值变化。
- `stop` 请求撤单、只减仓退出和核账。没有本次干净平仓凭据时保留独立保护。Trader 无法核清时不能完成干净停机，systemd 在单元停机超时后终止它，`OnFailure` 启动 Watchdog；这次 `stop` 以未确认平仓结束，待 `status` 显示 Watchdog 已接管并核清后再次执行 `stop` 完成交还。
- `upgrade-watchdog` 只用于 Watchdog 持有未交还接管、而它运行的发布无法核清或无法给出干净停机凭据的情形，见[接管未交还时更换 Watchdog 的发布](#接管未交还时更换-watchdog-的发布)。

本地需要 Git、SSH、rsync、Python 3、项目 [Rust 工具链](rust-version)、llvm-tools、目标标准库与离线 Cargo 依赖。脚本探测目标架构和 glibc，跨平台或 glibc 不同时还需要 Zig 和 cargo-zigbuild。构建输出位于 `target/mm-releases`。目标机需要 x86_64 或 aarch64 Linux、glibc、systemd、busctl、Bash、Python 3、rsync、flock、用户管理工具和非交互 sudo。发布摘要用于完整性检查，软件版本使用 Git SHA。

### 操作者连接中断

除 `status` 外，目标机上的流程不依赖操作者的 SSH 连接。输出经本机中继同时追加到 `/var/log/mm-deploy-mm.log`（root，0600），连接断开或本地命令被超时终止后流程继续执行到结束，失败时照常请求 Watchdog。此前连接断开后流程会在下一次输出时被 SIGPIPE 终止，位置不定。

本地看到连接中断提示后先执行 `status`。流程仍在运行时，其他改变实例的命令返回 `another mm operation is in progress`（退出码 75），等它结束。然后重新执行同一命令：`stop` 依据 `handback.pending`、应急账本和 `handback.json` 续做或确认已完成；`upgrade-watchdog` 发现 Watchdog 已运行目标发布时不做任何切换。连接中断时上传目录留在目标机 `/var/tmp/mm-upload.*`，不自动删除，因为目标机流程可能仍在读取。

### 接管未交还时更换 Watchdog 的发布

```bash
bash deploy/bin/mm-deploy.sh upgrade-watchdog tokyo
```

**何时使用。** Trader 已停，Watchdog 持有未交还的接管（存在 `emergency/core.wal`），而它运行的发布有缺陷，无法核清某条命令或无法以干净停机记录结束应急账本。此时 `stop` 不能交还，`start` 和常规安装又拒绝在接管未完成时进行。本命令把修复后的发布放到这个 Watchdog 之下，由新程序续接同一份应急账本。其余情况一律使用 `stop` 和 `start`。

与 `start` 相同，它构建本地已提交的 main（或使用 `MM_RELEASE_ID` 指定的已构建发布）并上传，随后在目标机同一把 `flock` 下执行。

**切换前检查，任何一项不满足即拒绝，此时没有任何改动，原 Watchdog 继续运行。**

- `/etc/mm/mm.env` 合格，实例为 binance live，实例目录与 `config.json` 存在且不是符号链接。
- `mm-real@` 不处于 active、activating、reloading、deactivating，其 cgroup 内没有残留进程。
- 存在未交还的接管：`emergency/core.wal` 是普通文件。不存在时提示改用 `stop`、`start`。
- `/opt/mm/current` 指向 `/opt/mm/releases/<id>` 下清单摘要与目录名一致的发布。
- 上传的发布按本机架构以生产模式通过清单校验，复制到发布目录后再校验一次。
- 发布内的 systemd 单元文件与 `/etc/systemd/system` 中已安装的逐字节相同，文件集合也相同。有差异时拒绝：改单元必须走常规安装。
- 发布内的 `live.json` 与已安装发布的逐字节相同。配置变化不得经由本路径。

检查通过后，发布目录按常规安装的同一段代码发布到 `/opt/mm/releases/<id>`（root 属主、只读权限、逐文件与目录同步、不跟随符号链接；同名目录已存在时必须通过相同清单校验，不覆盖）。这一步在原 Watchdog 运行期间完成。

**切换。** 停止 Watchdog；确认全部 mm 单元已停且接管仍在；原子替换 `/opt/mm/current`；启动 Watchdog；在该单元的 systemd 启动超时内，从租约文件观察到本次启动后由 Watchdog 身份写入的两次不同记录（接管任期、加载应急账本后续租），并核对其进程实际执行的是新发布。没有 Watchdog 的时间只有它自身的停机、一次符号链接替换和启动。单元文件未变，不执行 `daemon-reload`。

**失败与留下的状态。**

| 情形 | 结果 | 退出码 |
|---|---|---|
| 切换前检查拒绝 | 未改动，原 Watchdog 仍在运行（新发布目录可能已发布，无害） | 非零 |
| 停止 Watchdog、替换 `current` 失败，或被 HUP、INT、TERM 打断 | 停掉未确认的 Watchdog，`current` 指回原发布，启动原发布的 Watchdog | 非零 |
| 新 Watchdog 启动失败、退出、进入自动重启，或进程不是新发布 | 同上，回到原发布并启动 | 1 |
| 新 Watchdog 仍 active 且运行新发布，但超时内未见到两次续租 | 不回滚，保留正在保护的新 Watchdog；用 `status` 继续观察 | 4 |
| 新 Watchdog 以成功状态自行结束 | 不回滚，重新请求启动新发布的 Watchdog；用 `status` 确认后执行 `stop` | 5 |
| 回滚时无法指回原发布 | 输出 `current` 实际指向，并在它指向的发布上请求 Watchdog；必须用 `status` 核对 | 原失败码 |
| 回滚或中断后无法启动 Watchdog | 输出 `watchdog start failed: no watchdog is running`，必须立即人工检查 | 3 |
| 连接中断 | 目标机流程继续到上述某一结果，见[操作者连接中断](#操作者连接中断) | — |

回滚只能回到本次切换前的发布。重复执行时若 `current` 已指向目标发布，没有可回滚的对象，失败时只重新请求 Watchdog。

**绝不做的事。** 不交还，不启动 Trader，不执行 `daemon-reload`，不安装或修改单元文件，不读写租约、主账本、应急账本、`handback.*` 或实例配置，不删除任何发布目录。原发布留在 `/opt/mm/releases` 作为回退；之后的 `start` 只删除它启动前 `current` 指向的那一份，更早的目录由维护者决定何时处理。

成功后用 `status` 确认 `mm-watchdog@mm.service running_release` 等于 `installed_release`，等 Watchdog 核清，再执行 `stop` 交还，然后 `start`。

### 每次干净切换重新预热

正常停止后清除模型临时文件和模型状态文件。新程序启动并确认主写者续租后删除上一份已识别的发布目录。构建、上传和预热占用停机时间。

再次启动时，Trader 在原交易账本上提交 `BeginWarmup`，撤销旧模型和报价权限，清除 Hawkes 记忆、曲面及学习统计，直接使用新的实盘观测预热。没有固定预热时长。真实订单、成交、资金、手续费、授权、水位、接管证据和账本历史继续保留。异常中断没有干净停机凭据时保留恢复证据。启动后的交易所核账仍是新增风险的前提。

### 启动与交还的失败语义

- 目标机使用 `flock` 串行化改变实例的命令（`stop`、`start`、`install`、`upgrade-watchdog`），`status` 仍可读取。启动从 `busctl --json=short` 读取 Trader 单元的 `TimeoutStartUSec`。等待旧租约失效、等待本次主写者凭据各受该有限超时约束。它只限制服务管理等待，不能延长写入权限。
- 冷启动先确认旧租约已过期，启动后观察本次请求后的续租，不要求任期增加。读取使用共享文件锁、记录哈希、配置时钟域、主写者身份和本机单调时钟。损坏记录、时钟倒退、超时和 Trader 退出都不能证明启动成功。启动脚本不写入或重置租约。
- 正常确认主写者后启动 Watchdog。启动失败、交还中断、未确认平仓或脚本收到 HUP、INT、TERM 时，退出处理请求启动 Watchdog，并保留失败状态。Trader 单元失败时也通过 `OnFailure` 请求保护。服务 active 不能证明保护心跳、接管或订单资格有效，发送仍依赖 Rust 围栏、实时心跳、账本与所有既有校验。
- 停止回执在新运行开始时作废，干净报告落盘后才持久化本次 ID。服务已停止且无 InvocationID 时只考虑该单元最新日志记录，身份缺失时拒绝用旧报告证明平仓。停 Watchdog 后再次检查接管。未完成交还时禁止启动新实例。
- Trader 与接管后的 Watchdog 共用同一停机流程。保护进程接管后，交还直接要求已验证的应急 WAL 以干净停机记录结束。没有合格回执时拒绝交还并请求重新启动保护。部署程序只校验本地凭据和账本完整性，不再复制并截断日志推算交易所状态。
- 租约仅允许新建主账本时初始化。续租和接管先同步新记录，再原子替换。恢复已有账本时缺少租约会阻断启动。
- Trader 在加载状态前记录租约，申请主写入权时在同一把锁下逐项核对。期间发生接管或续租会终止该次启动。只有取得主写入权后才消费交还标记，解除接管停机状态仍须完整对账。
- Watchdog 应急恢复独立校验账户、合约、请求预算和退出能力。普通报价费率表失效或学习策略不可用时，禁止普通报价，仍保留应急保护路径。
- 交还标记只接受当前格式 `{"sequence":123,"chain_sha256":"…"}`，哈希为提升账本末帧的 64 位小写十六进制摘要。旧版单序号标记不能用于授权。
- 已绑定的服务即使本地订单为空，也会在停机或接管时撤销绑定交易对的全部普通订单和条件订单，包括非本进程创建的订单。停机结清要求普通订单和条件订单均收到撤单确认，完整账户对账须在两次确认后开始。停机途中已经在进行的旧对账不能作为结清依据。
- core.wal 是单一永久交易账本。旧格式不能直接升级，切换前核清持仓、未决责任和已用授权并保全旧账本。所有模型从实时行情预热。
- 每次交还重新验证最新应急账本，在独立目录复制，核对序列与链哈希后提升，旧主账本和中断的提升分开保留。写完 `handback.json` 并持久化后才归档应急目录。中断后重新执行 `stop`。保留旧主账本与交接记录。
- 机器断电、SIGKILL、时钟域变更及 systemd 或磁盘故障可能阻止退出处理或保护启动。恢复前检查两个单元、真实租约、交易账本、未决责任与交易所账户。不得手工改租约或用旧报告解除保护。上述分支仍待目标机验收。

代码包不携带模型。Trader 内持续递归学习同一模型、复用同基统计，统计复核时间不等于生产有效期。前台读取仍适用的完整 Model+Value；新发布原子切换，真实经济/事实/保护不适用时限制对应动作。当前发单资格以 #408 实际证据判定。

## 只读状态查询

服务器主进程在后台运行，不需要终端保持打开。SSH 只用于操作、查看和诊断；关闭终端、离开或网络中断，不应停止服务器进程或使订单失去保护。

`exchange-connectors status` 提供只读状态查询。以下命令使用实例环境文件中的 `VENUE`、`SYMBOL` 和 `ENVIRONMENT`，以及指向实际实例目录的 `INSTANCE_DIR`。
将 `INSTANCE_DIR` 设为对应部署实例目录，例如 `/var/lib/mm/mm`。

先从实例配置读取上限。查看器使用核账周期作为请求等待上限，并按日志发布周期刷新。

```sh
MAX_BYTES=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["maximum_record_bytes"])' "$INSTANCE_DIR/config.json")
TIMEOUT_MS=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["execution"]["recovery"]["maximum_cycle_ms"])' "$INSTANCE_DIR/config.json")
INTERVAL_MS=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["runlog"]["maximum_file_age_ms"])' "$INSTANCE_DIR/config.json")
```

### 单次状态查询

单次查询，连接实例的只读状态 Socket（`/var/lib/mm/mm/status.sock`），打印核心状态快照并立即退出。查看器**只能读**，不获得任何控制权限。

```sh
/opt/mm/current/bin/exchange-connectors \
  --venue "$VENUE" --symbol "$SYMBOL" --environment "$ENVIRONMENT" \
  --maximum-bytes "$MAX_BYTES" --timeout-ms "$TIMEOUT_MS" status --socket "$INSTANCE_DIR/status.sock"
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
  --maximum-bytes "$MAX_BYTES" --timeout-ms "$TIMEOUT_MS" status --socket "$INSTANCE_DIR/status.sock" --watch --interval-ms "$INTERVAL_MS"
```

序列缺口与不连续时钟分别记录。恢复时核对 WAL 水位和受影响的预测覆盖。核账与保护独立进行。见[运行手册](../docs/OPERATIONS.md)。

状态 socket 在快照尚未发布时返回 `snapshot_not_ready`。当前监视面板对缺失状态显示解析提示。快照年龄从发布时的单调时钟计算。监视接口的本版现场验证见[实现状态](../docs/IMPLEMENTATION_STATUS.md)。

### 故障记录

在 Runlog 的 `runlog-*.ndjson` 中查看 `category=fault`。按 `wal_seq` 关联同一实例的权威事实、保护动作和恢复结果。记录包含触发原因、时间、模型与快照身份、仓位及未决义务计数和有限数量的内部身份。Runlog 分两类保留，共用 `maximum_total_bytes` 字节预算。调试类（连接、行情、门、命令、分阶段延迟、决策）写入 `runlog-<启动时间>-*.ndjson`，超过 `debug_window_ms` 即回收。摘要类（进程启动与退出、停机、故障、恢复、WAL 恢复及每窗口一条的 `operating_window` 经营记录）写入 `runlog-summary-*.ndjson`，不按时间回收：每个 UTC 日或写满预算余量的一半换一段，目录超出预算时先删最旧的摘要段。保留时长等于预算除以实际写入速率；需要更长时把配置里的 `runlog.maximum_total_bytes` 调大。

使用实例参数和交易账本路径验证账本完整性。

```sh
/opt/mm/current/bin/exchange-connectors \
  --venue "$VENUE" --symbol "$SYMBOL" --environment "$ENVIRONMENT" \
  --maximum-bytes "$MAX_BYTES" wal-verify --wal "$CORE_WAL"
```

## 故障诊断

停机、故障和保护动作的原因写入服务 stderr（journald）和有界 Runlog，用 `wal_seq` 关联 Core 事实。

状态诊断分别记录 Keep/Wait、无正优势、候选不合法、模型或数据缺口、资源阻塞与保护动作。Control 安装只证明一次生命周期事件。

[状态恢复与停止处置](../docs/OPERATIONS.md)

## 在线学习与经营证据

从 Trader 取得模型身份、消费切面、冻结预测、实际曝光与反馈成熟记录，核验公开条件参数及最小私有执行校准进入后续估值；不维护自身历史策略训练。公共样本与自身订单分别归属，冷启动不设置固定私有成交门。

## 东京主机新合同验收

使用[分阶段放行](../docs/IMPLEMENTATION_STATUS.md#生产流水线与证据分级)记录实测负载、事件率、延迟分位、积压与资源占用。阶段回执绑定构建、模式、配置、模型和 WAL 水位。文档中的 CPU 时间估算仅用于制定测量预算。

目标机核对持续及突发输入、CPU 和内存压力、峰值积压、最老未消费事实、WAL 提交、保护发送与续租尾延迟，以及长期 RSS 与磁盘占用。背压时有界后台让位，账务及未决命令持续处理。

发布、控制安装、真实发送和经济效果分别记证。真实运行的版本、水位与未通过项见[实现状态](../docs/IMPLEMENTATION_STATUS.md)。

## 最终交易连接验收
普通 Post/Amend/Cancel 只走长期 ws-fapi；核对账户实际密钥支持、权限、唯一发送者、连接轮换、共享 ORDERS 与实际 IP 权重池、未知命令核账、独立 Watchdog。禁止普通 REST 自动回退重发。支持等价且更快的查询/流优先迁移，其余必要 REST 明列原因。目标机按 OPERATIONS 与最终规范实测；没有发单授权不做真实命令实验。


交接、恢复异常路径及目标机实际吞吐/首份发布检查见 [实施现状](../docs/IMPLEMENTATION_STATUS.md) 与 [#408](https://github.com/highfreqymjz/binance-usdc-mm/issues/408)；资源验收按 [最终规范 §6](../docs/FINAL_SYSTEM_DESIGN.md)。不得以重启代替解决 ingress overload，不得因模型复核/普通参数更新反复丢失可用价值。

### 算法资源验收
历史验收索引 A0/A1–A10 不是部署授权或实现完成证明。获准版本记录实际 SHA、首份/连续发布、完整候选、失败阶段、状态/边数、CPU/steal/RSS/cgroup v1/v2、积压与学习。不能用扩容、延长视界/TTL、放宽财富证书、强制交易或无报价低延迟冒充通过。保护、WAL、交还不变；见 #407/#408/#409。

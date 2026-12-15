# 实时系统部署

旧版本退出、权威状态交接与数据清理见[迁移清单](../docs/SYSTEM_INVARIANTS.md#5-迁移与交接)。

本页记录当前 Live 配置、发布和只读查询入口，不是新的数学或授权合同。最终发布、真实账户授权、证据交接和验收以[最终设计](../docs/FINAL_SYSTEM_DESIGN.md) 为准。

## 放行与连续经营合同

v1.0 发布源码、数学及权威不变量、#408 第一阶段资格及维护者实际 release 批准在先。不设置单独历史统计或容量研究前置任务；性能在实际生产链验收。前台只读适用的联合反应式价值表、默认直接联合价量枚举（实测必要才有效剪枝）、成交/终态重评；后台同一 Trader 内有界预测/累计现金矩价值发布及最小私有校准。无独立 Learner、回测或策略训练。实测 committed cut→Diff 各分位数、可估覆盖、沉默原因、补单、资源；授权经营后真实在簿率、实际净财富；真实经营经济研究只在授权后进行，不要求先证明盈利。保护和 durable Attempt 优先，禁止长时间占核诊断。

## 发布反馈

当前发布入口完成构建、上传和安装。决策结果、模型身份、资格与拒绝原因通过 Live 实例的只读状态 socket、Runlog 和 Trader 进程内学习状态查看。部署前后的实际验证须按[数学验收](../docs/IMPLEMENTATION_STATUS.md#生产流水线与证据分级)及[实现状态](../docs/IMPLEMENTATION_STATUS.md)登记，并绑定源码、二进制、配置、模型和 WAL 水位。此工作树没有可执行的东京观察入口，源码或文档记录不能替代现场证据。

学习在 Trader 进程内运行（事件线程增量观察、一个低优先级后台求解线程），没有单独的 Learner 服务。实际资源占用在目标机核对 `mm-real@` 的 cgroup `memory.current`、`memory.peak`、`memory.events`，以及 `model_lifecycle.json` 中的学习开销。资源预算须依据目标机观测确定。

实例环境文件见下文「五个命令」。处理已确认的 WAL 尾部损坏时，恢复操作可指定 `TAIL_POLICY=repair-torn`。

复用同一个目标、工具链和 `--target-dir` 保存已编译依赖。正式构建使用 Cargo `--release`，打包保留 ELF 的行号信息，核验 ABI 后计算最终 SHA。构建秒数和发布二进制字节数记录在 `build-provenance.json`。

安装器核验发布摘要、清单、Linux ABI、配置权限、磁盘空间和服务账户。模型安装、撤回和学习统计的持久化见[运行手册](../docs/OPERATIONS.md)。

## 五个命令

一个固定实例 `mm`：Trader `mm-real@mm` 与独立 Watchdog `mm-watchdog@mm`。运维者只提供 `/etc/mm/mm.env`（0600，属主 mm）：`VENUE=binance`、`SYMBOL`、`ENVIRONMENT=live` 与 `BINANCE_API_KEY`/`BINANCE_API_SECRET`（或 Ed25519 的 `BINANCE_ED25519_API_KEY`/`BINANCE_ED25519_PRIVATE_KEY_PATH`）。没有 policy、授权文件、人工 SHA、截止日期、部署报告或审批步骤；启动器只核验发布清单完整性，并以自算的配置 SHA 启动。

```sh
bash deploy/bin/mm-deploy.sh start   "$TARGET_HOST"
bash deploy/bin/mm-deploy.sh stop    "$TARGET_HOST"
bash deploy/bin/mm-deploy.sh restart "$TARGET_HOST"
bash deploy/bin/mm-deploy.sh status  "$TARGET_HOST"
bash deploy/bin/mm-deploy.sh update  "$TARGET_HOST" "$BUILD_OUTPUT" --toolchain "$RUST_VERSION"
```

- `start`：首次启动在 `/var/lib/mm/mm` 由 `mm-mkconfig.py --policy` 读取发布包的 [live.json](live.json) 和交易所证据生成配置（新实例，inception 取首次账户配置请求的时间，双边报价，停止时 reduce-only 处置）；之后的启动恢复同一 WAL 与状态。已有实例由同版部署脚本处理 [execution.scheduling](../docs/OPERATIONS.md)，无需手改配置或重建实例。存在 `emergency/core.wal` 或 `handback.pending` 时由启动脚本执行可续交还：验证应急 WAL/checkpoint、复制并核对 head、保留旧账本、交还旧写入租约后恢复核账；不手工删除 WAL，不在责任未明时强行启动。
- `stop`：撤单、reduce-only 清仓至零、核账后退出；仅本次 systemd 调用的可信停止 receipt、干净且平仓且无接管才停止 Watchdog，否则保留保护。
- `restart` 在停机前校验配置。交还完成后复核摘要，按需更新调度字段，再启动服务。
- `status`：当前发布、两个服务的状态/CPU/内存与最近停机报告。
- `update` 从干净源码构建、上传并校验，在目标机预装后核对持久格式，用待发布程序离线校验配置。仅当原配置与候选配置都和预检摘要一致时才发布变更。Core 状态格式不匹配时在停机前退出。模型或快照升级仅在本次停机回执匹配、旧程序严格验链、确认空仓且零挂单零在途、无交还及其他停机责任后才切换。切换后复核同一 WAL 头，锁定并删除已退役的主日志、分段及检查点，最后同步目录。保留账户配置和核账身份。旧格式不交给新程序。相同版本继续原 WAL，拒绝降级。按新程序声明的文件名清理过期学习缓存。

### 启动与交还的失败语义

- 目标机使用 `flock` 串行化改变实例的命令，`status` 仍可读取。启动从 `busctl --json=short` 读取 Trader 单元的 `TimeoutStartUSec`。等待旧租约失效、等待本次主写者凭据各受该有限超时约束。它只限制服务管理等待，不能延长写入权限。
- 冷启动先确认旧租约已过期，重复启动观察本次请求后的续租，不要求任期增加。读取使用共享文件锁、记录哈希、配置时钟域、主写者身份和本机单调时钟。损坏记录、时钟倒退、超时和 Trader 退出都不能证明启动成功。启动脚本不写入或重置租约。
- 正常确认主写者后启动 Watchdog。启动失败、交还中断、未确认平仓或脚本收到 HUP、INT、TERM 时，退出处理请求启动 Watchdog，并保留失败状态。Trader 单元失败时也通过 `OnFailure` 请求保护。服务 active 不能证明保护心跳、接管或订单资格有效，发送仍依赖 Rust 围栏、实时心跳、账本与所有既有校验。
- 停止回执在新运行开始时作废，干净报告落盘后才持久化本次 ID。服务已停止且无 InvocationID 时只考虑该单元最新日志记录，身份缺失时拒绝用旧报告证明平仓。停 Watchdog 后再次检查接管。存在未核账的交还或接管时，禁止按已平仓实例处理不兼容升级；既有实例无法读取持久格式时拒绝切换。
- 交还前用 `wal-exposure` 读取应急账本末态：仓位未确认为零、仍有在簿订单或未结命令时拒绝交还，Watchdog 重启并继续其授权退出（撤单、reduce-only），归零后再执行 `start`。Trader 启动期（回放 WAL、恢复学习）尚未取得租约、Watchdog 尚未启动，此规则保证该期间没有无人保护的敞口。
- 每次交还重新验证最新应急账本，在独立目录复制，核对序列与链哈希后提升，旧主账本和中断的提升分开保留。写完 `handback.json` 并持久化后才归档应急目录。中断后重新执行 `start`；不要删除部分副本、旧主检查点或接管记录。旧主检查点在归档内，学习连续性须以实际恢复记录为准。
- 机器断电、SIGKILL、时钟域变更及 systemd 或磁盘故障可能阻止退出处理或保护启动。恢复前检查两个单元、真实租约、WAL、检查点、未决责任与交易所账户。不得手工改租约或用旧报告解除保护。上述分支仍待目标机验收。

交叉编译时在 `update` 命令后追加目标和 glibc 参数；`VERSION` 是已安装并批准的精确 Rust 版本（需同工具链的 `llvm-tools`）。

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

窗口内缺失的诊断按证据未覆盖处理。验证 Core WAL 和检查点锚点时，使用实例参数和配置中的 Core WAL 路径运行：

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


交接、恢复异常路径及目标机实际吞吐/首份发布检查见 [实施现状](../docs/IMPLEMENTATION_STATUS.md) 与 [#408](https://github.com/highfreqymjz/binance-usdc-mm/issues/408)；RSI 按 [最终规范 §6.4](../docs/FINAL_SYSTEM_DESIGN.md)。不得以重启代替解决 ingress overload，不得因模型复核/普通参数更新反复丢失可用价值。

### 算法资源验收
最终规范 §4.4 A0/A1–A10 不是部署授权或实现完成证明。获准版本记录实际 SHA、首份/连续发布、完整候选、失败阶段、状态/边数、CPU/steal/RSS/cgroup v1/v2、积压与学习。不能用扩容、延长视界/TTL、放宽财富证书、强制交易或无报价低延迟冒充通过。保护、WAL、交还不变；见 #407/#408/#409。

# 实时系统部署

本页为当前安装工具与操作接口说明，不是新的数学或授权合同。最终发布、账户 Shadow/Real 隔离、兼容恢复和验收以[最终设计](../docs/FINAL_SYSTEM_DESIGN.md) §11–13 为准；命令可运行不代表新模型已经实现。下文公共 Shadow 安装路径不具备真实账户资格。

公共 Shadow 首装使用 `mm-mkconfig.py --policy` 指定经营和资源策略，`--out` 指定空实例目录。策略的顶层字段为 `deployment`、`account`、`account_policy`、`exit_reserve_numerator`、`exit_reserve_denominator`、`money_decimals`、`core` 和 `runtime`。`core` 提供经营授权、请求预算和安全策略，`runtime` 提供进程与存储预算。WebSocket 使用经营方显式声明的本地限流窗。

生成器通过同目录下的 `exchange-connectors query instruments` 获取实际交易规则和 REST 请求窗，记录响应 SHA-256，再用 `shadow --validate-only` 校验临时配置。校验通过后才原子发布。公共手续费为 null，保证金档位为空；涉及账户保证金的计算需要真实档位。已有实例在核对 WAL 绑定后使用 `--replace`。源码目录运行时可用 `--bin` 指定二进制。

2 vCPU、约 1.9 GiB 主机的 Learner 单元初始预算为 `MemoryHigh=512M`、`MemoryMax=600M`，包含其子进程。部署后用 `systemctl show mm-learner@实例名 -p MemoryCurrent -p MemoryHigh -p MemoryMax -p ControlGroup` 核对实际生效值。在相应 cgroup 的 `memory.events` 中检查 high、max 和 oom_kill 的增量，同时确认 Learner 消费水位仍在推进。预算调整依据目标机实测。

实例环境文件位于 `/etc/mm/<instance>.env`，权限为 0600。设置 `VENUE=binance`、实例实际的 `SYMBOL` 与 `ENVIRONMENT`。公共 Shadow 不配置交易密钥。经授权的账户进程使用 `BINANCE_API_KEY` 和 `BINANCE_API_SECRET`，密钥禁止提现和转账。单独核验版本授权与处置范围。处理已确认的 WAL 尾部损坏时，恢复操作可指定 `TAIL_POLICY=repair-torn`。

复用同一个目标、工具链和 `--target-dir` 保存增量编译缓存。本地保留带调试信息的可执行文件；打包脚本使用 LLVM 工具精简 staging 副本，再核验 ABI、计算最终 SHA。构建秒数和发布二进制字节数记录在 `build-provenance.json`。此构建配置的热路径性能仍待实机测量。

最终发布包含单写者 Trader、无发送权限的 Learner、独立 watchdog，以及真实查询与只读监控入口。安装器须核验构建 SHA、清单、目标 Linux ABI、配置权限、磁盘空间和服务账户。模型由持续运行的 Calibration/Learning Core 实时预热、校准、优化并发布；回放、诊断冻结及离线复算工具从部署包和预检依赖删除。现有脚本与最终合同之间的差异见[状态](../docs/IMPLEMENTATION_STATUS.md)。

Shadow 使用独立实例目录，关闭命令传输并清除交易密钥。Real 独立核对授权文件的配置/二进制 SHA、账户、标的、期限和处置范围。授权文件位于 /etc/mm/<instance>.authorization.json，禁止组或其他用户写入。切换发布前先撤险、核账、确认残仓交接并停止旧服务。Trader 和 Learner 分配独立资源与权限，确认 Learner OOM 后 Trader 继续处理事实与保护。启动先恢复有效参数、统计、水位和待成熟真实订单标签，再对缺失或失效部分进行实时预热；模型就绪由证据与动作资格判定，而非固定时长。

## 当前发布脚本与授权文件

在构建机使用统一入口。SSH 用户需要具备目标安装目录的写权限。下列变量分别指定目标主机、持久构建输出目录和已安装的精确 Rust 版本。

```sh
bash deploy/bin/mm-deploy.sh "$TARGET_HOST" "$BUILD_OUTPUT" --toolchain "$RUST_VERSION"
```

脚本从目标机读取当前发布清单，核验摘要后比较源码提交。工作树须干净。仅文档变化时，构建、上传和安装均跳过。有运行文件变化时，默认将验证后的代码包并排安装，当前服务继续使用原版本。交叉编译时，在同一命令后追加下文的目标和 glibc 参数。

若本次安装需要同时激活，先完成旧发送者隔离、未决命令核账并停止相关服务，然后将 `--switch` 放在输出目录与 `--toolchain` 之间。安装器会再次核对服务状态。切换后在目标机执行 `systemctl daemon-reload`，按实例恢复并核验 Shadow。若已经并排安装，直接通过安装器切换到已核验的版本目录即可。

代码包不携带模型。模型就绪由实时 Learner 发布的版本及 Trader 对当前域的核验确定。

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
sudo systemctl daemon-reload
```

macOS 等开发机构建相同 GNU Linux 产物时，先在专用工具目录准备精确 Rust 版本、该版本的目标标准库和 `llvm-tools`、Zig、cargo-zigbuild。无需修改全局默认工具链。显式交叉命令为：

```sh
deploy/bin/mm-release-build.sh --out /absolute/build-output --toolchain VERSION \
  --cross-zig --target x86_64-unknown-linux-gnu --glibc-version 2.39 \
  --target-dir /absolute/linux-target
```

`2.39` 仅是已审计 Ubuntu 24.04 主机的实际 glibc；其他主机须先只读核验，不能把它作为通用默认值。脚本使用 `--locked --offline`，依赖必须已按 Cargo.lock 缓存。构建拒绝未提交或未跟踪源码，构建结束再次核对提交和工作树。`target_triple` 保持标准 Rust triple；Zig 的 glibc 后缀单独记录在 `build-provenance.json`，连同 host、Zig/cargo-zigbuild 版本一起被 manifest 覆盖。`abi.json` 从发布副本中的唯一 ELF 读取 SHA、CPU、动态加载器、全部共享依赖及版本要求，并拒绝超过声明 glibc 上限的符号。

v2 清单仅接受列明的运行文件、systemd 单元、ABI 和构建记录。安装器在锁内核验清单 SHA、文件摘要、可执行权限与 ELF 架构，复核临时副本后原子发布。切换前必须停止相关服务。目标主机依赖、持久状态恢复和 Shadow 决策须在目标机分别验证。

### Real 启动授权文件

`/etc/mm/<instance>.authorization.json` 必须为 root 或服务用户控制的普通文件，禁止组/其他用户写入。启动器通过同一 no-follow 文件描述符检查权限并限长读取，拒绝重复、缺失或未知授权字段；配置也须为同等权限的普通文件，SHA 与作用域由同一份已读配置字节计算。启动器把已批准 SHA 传给 Rust 的必填 --approved-config-sha256；Rust 对同一 no-follow 描述符读到的字节先核对 SHA，再解析，拒绝启动器检查后的替换。人工批准后填写以下字段；脚本不会生成授权或默认预算：

- `schema`: `mm-real-authorization-v1`；`approved_by` 为真实批准者。
- `approved_at`、`expires_at`: 带 UTC offset 的 ISO 8601 时间，启动时必须处于有效区间。
- `config_sha256`、`binary_sha256`: 实际配置和当前 `exchange-connectors` 文件的 SHA-256，升级后重新批准。
- `scope`: 对象，且仅包含 `venue`、`environment`、`symbol`、`account`、`exit_policy`，全部与环境及配置一致。

启动许可有效期不能替代 Core 经营合同的绝对 `expires_ns=T`。资本/损失/方向/明确的额外限制/终端 g 等由完整配置哈希及 Core 风险门绑定，运行中遵守 T；授权文件不是当前账户费率/权限证据。Real 不自动重启。Shadow 配置硬拒绝执行能力，并清除 `BINANCE_API_KEY/SECRET` 环境变量。

## 运维接口：mm status / mm monitor / mm incidents

服务器主进程在后台运行，不需要终端保持打开。SSH 只用于操作、查看和诊断；关闭终端、离开或网络中断，不应停止服务器进程或使订单失去保护。

`deploy/bin/mm` 只允许 `status`、`monitor`、`incidents` 三个只读命令；其他受权运维入口需显式调用 `exchange-connectors`。

### mm status

单次查询，连接实例的只读状态 Socket（`<instance>/status.sock`），打印核心状态快照并立即退出。查看器**只能读**，不获得任何控制权限；Shadow 仅开放 status.sock，不开放 control.sock。

```sh
/opt/mm/current/bin/exchange-connectors status --socket /var/lib/mm/binance-BTCUSDC/status.sock
```

输出包含六个固定区域：

| 区域 | 内容 |
|---|---|
| Process | 语义层级（ProcessAlive → FeedsHealthy → ModelSupported → ExecutionAuthorized → SafeToAddRisk）、序列号、时钟 |
| Market | Book 有效性、公共数据年龄、健康剩余时间 |
| Model | 版本、校准版本、故障/不可用原因、Readiness 三项就绪 |
| Trading | 活跃/待处理/未知订单数、持仓、等价现金、标记财富 |
| Risk & Protection | Deadman 武装、暂停原因、恢复问题 |
| Performance | 快照发布时间、过期延迟 |

### mm monitor

持续刷新的只读终端面板，按 `q` 退出，按 `r` 手动刷新。**退出只关闭查看器，不会停止交易进程。**

```sh
/opt/mm/current/bin/exchange-connectors monitor --socket /var/lib/mm/binance-BTCUSDC/status.sock --interval-ms 1000
```

任何数据过期都显示 `Stale`，绝不填零；没有健康快照时显示 `snapshot_not_ready`，绝不展示绿色假健康。

### mm incidents

列出 Runlog 目录中 Incident Ring 的事故记录和证据引用：

```sh
/opt/mm/current/bin/exchange-connectors incidents --runlog-dir /var/lib/mm/binance-BTCUSDC/logs/rolling
```

## 告警分级

告警通过 `alerts.rs` 已有命令接口发送到本地文件，并按严重度分级：

| 等级 | 示例 | 处理 |
|---|---|---|
| Critical | 未知活动订单且失去核账能力、WAL 不可持久化、独立保护不可用 | 立刻冻结新风险，执行合法保护 |
| High | 私有源断裂、账户费率失效、重启后状态未核对 | 阻止相关风险动作并通知 |
| Warning | 尾延迟持续恶化、CPU Burst 额度不足、存储保留时间趋近下限 | 提前告警，安排处理 |
| Info | 发布完成、Shadow 正常启动 | 不主动刷屏，状态查询可见 |

`EconomicWait` 本身不是故障；Shadow 无真实自有订单时出现 `ModelUnavailable` 可能是符合预期的状态；但 Real 持有未决订单且保护机制无法正常运行，必须按风险处理。

[状态恢复与到期处置](../docs/OPERATIONS.md)

Real 的处置授权需区分正常 post-only 报价、主动 reduce-only 与模型失效时的紧急减仓，绑定账户、合约、版本和时限。旧版仅被动处置的授权不能隐式扩大。

## 预热与在线校准运行证据

Trader 与 Learner 全程并行，后者不持有交易发送权限。监控须记录预热状态、公共与自身订单覆盖、当前参数和策略身份、统计消费水位、待成熟标签、前瞻评分、发布年龄、适用域与拒绝原因。真实订单的未成交暴露、删失、Fill–Markout–Exit 和费用须进入持续校准；没有 Real 授权时仅验证公共预测与无发送计算链。校准闭环和重启恢复有效统计是正式发布要求，删除离线复算工具不能删除这些能力。现有脚本说明仅对应当前实现，最终迁移状态见实现状态文档。

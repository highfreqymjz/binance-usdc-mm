# Binance 生产部署：目标架构与当前安装器的差距

## 2026-11-22 目标部署与现行入口（两者不能混淆）

**最终目标：一个持有唯一真实账务与订单/发送权限的 Trading Core 进程、一个独立常驻无凭据/无下单能力且受 cgroup 限制的 Learning Core 进程，以及独立 fenced watchdog。** 共同数学核不复制为两套经济策略；Learner 只读提交过的 Core/Evidence WAL 水位和成熟自身订单结果，后台拟合、构建可复用 continuation 和内容寻址模型；Trader 校验并追平水位后才 WAL 原子安装。完整部署/算法/权限合同见 [双核心实施计划](../docs/DUAL_CORE_IMPLEMENTATION_PLAN.md)。

**当前代码已有独立常驻 `learner-evidence` CLI、持久 WAL 消费游标/模型评分、短命 `model-build`，以及有限支持域的跨事件 continuation；但仓库没有经核验的独立 Learner systemd/ACL/cgroup 双进程部署。** Trader 仍保留部分协调线程。以下命令不能凭空授予资金权限。必须在目标 Linux 复核恢复与 OOM 隔离、WAL 归档水位、完整后验和 QVI；现存纯公开配置中的资金/库存值为占位，不能用于完整生命周期。参见[配置与证据真值账](../docs/CONFIG_AND_EVIDENCE_TRUTH.md)。


发布包分别绑定模型版本与资金委托。新校准包先在 hard no-send Shadow 观察行动覆盖、超时和队列积压，再核验同一账户费用及授权。

部署验收只认冻结版本、配置、模型与主机的原始记录；参见[关闭表](../docs/IMPLEMENTATION_ROADMAP.md)。先核保护职责，不在活跃 Real 上争抢资源。

本页按照[最终设计](../docs/FINAL_SYSTEM_DESIGN.md)规定部署目标；多 Agent 文件 Owner 和集成次序见 [协作规则](../AGENTS.md)。**当前 `deploy/` 已安装 Shadow、受权 Real 与独立 fenced watchdog 三种运行单元，并采用不可变 Release 目录布局**，但还不是已验收的 Real 生产安装器；实际代码缺口见[实施状态](../docs/IMPLEMENTATION_STATUS.md)，权限和操作见[运行手册](../docs/OPERATIONS.md)。

> **2026-11-16 历史源码修复（非当前版本验收）：** Real 启动器已要求 `private=true`；Shadow/Watchdog 默认使用 `/opt/mm/current/bin/`。Watchdog 不再创建空 WAL 或发送无效 `--resume` 参数，默认持续监视租约；停止只通知自身及 `emergency/core.stop`。不可变安装执行完整文件/平台校验，且所有 mm 单元停止后才切换。这些是源码与本地定向核验；目标 Linux、账户保护和全链路时延仍为 NotVerified。

## 最终部署合同

- **Linux Release Build**：使用锁定 Rust toolchain / Cargo.lock / Release profile，在原生 GNU Linux 或显式 Zig 交叉工具链中产生目标 Linux 二进制。交叉路径必须声明 CPU triple 与目标 glibc 上限，并检查实际 ELF 的加载器、共享依赖和 GLIBC 版本要求。不能把 macOS 可执行文件直接上传到 Linux；也不能在繁忙 Real 服务器上边编译边交易。
- **双 crate、双计算进程、仅 Trader 有 Shadow/Real**：最终复用 `mm-core` 共同数学库，独立 Trader 和 Learner 二进制分别运行；只有 Trader 具备 Shadow 或独立授权 Real。现有安装器仍提供一套服务与它启动的短命 model-build，不等于独立常驻 Learner。**一套 Shadow unit / launcher**：真实公共数据、完整模型时的 no-send QVI，否则只读 `ModelUnavailable`。**一套经授权 Real unit / launcher**：相同 Core，真实私有账户和发送能力。独立 fenced watchdog 只负责撤单/核账/必要减险，不是第三个策略。
- **不可变 Release**：二进制 SHA、代码提交、配置 schema、不可变模型语义/后验表示/认证域与净财富继续价值一致的 SHA、绝对授权 T/处置 g、方向/持有时限及风险/学习委托、Binance 最新规则/费率身份与权限共同构成发布 manifest；交易所事实必须在启动时重新从 API 获取，不因 manifest 就认定永久有效。
- **部署目录**：`/opt/mm/releases/<sha>/`、`/opt/mm/current`、`/etc/mm/`、`/var/lib/mm/model/`、`/var/lib/mm/state/`、`/var/lib/mm/logs/{rolling,incidents,reports}`；凭据最小权限，不入 Git 或日志。
- **保护**：Real 首单前启用 Binance 交易所 `countdownCancelAll`，独立 watchdog 已可接管/Cancel All/查询；停止后必须核验普通及适用条件/Algo 订单和真实仓位。`Clean` 只有真实核账才可声明，无法联系交易所则保留 `Unclean`。
- **日志**：正常完整 Debug 默认 60 秒（可 30–60 秒）有界循环；关键交易 WAL 与异常前后证据独立留存。分段记录 Receive→Proposal→Send/ACK、因果和交易所时间，真实 P99.9 目标不是当前实测。
- **升级**：先 Freeze 新风险→撤单/核账→核验剩余仓位/UNKNOWN、模型后验、继续价值和 WAL、实际已消耗 r→上传不可变版本→目标机 Shadow→单独人工授权 Real。
- **正常后验状态变化不发布**：同一 M 合同下真实 Fill/未成交/新消息只更新 b 并评价已认证域内 V^M；模型语义/适用域/终点/风险合同改变时才需要新相容价值版本。
- **绝对终点**：到用户声明 T 时停止正常 Maker 新风险，执行 g 撤单/核账/处置；T 后可能仍有未决确认、费用或退出失败，继续真实账务与保护而非立即宣告 Clean。
- **不运行 CI/模拟场**：Linux 服务器上的真实 Shadow 和必要安全/性能检查按风险人工执行；没有 GitHub Actions、策略 Replay、虚拟订单或盈利回测。

## 当前安装器实际行为

`deploy/bin/mm-install.sh --no-build --target-dir DIR` 仅用于非生产开发安装（二进制在 `DIR/release/`），manifest 明确标记 `production=false`。生产使用后述 build/install 链。开发安装包含：

- 不可变 Release 目录 `/opt/mm/releases/<sha>/bin/`（全部二进制、启动器和 manifest 的 SHA 命名），并原子切换 `/opt/mm/current -> releases/<sha>/`；
- `exchange-connectors`（live）与 `exchange-offline`（`--no-default-features --features offline-tools`，不含发送入口）；
- 唯一 `mm-shadow-run` + `mm-shadow@.service`：运行 `shadow`。没有 `model_release_file` 也没有 `model_lifecycle` 时只读采集并在 runlog / 退出报告写 `ModelUnavailable`；配置 `model_lifecycle` 后服务自己从已提交的真实行情预热、建模并安装（见[运行手册](../docs/OPERATIONS.md) 3a）；有 SHA 绑定的 Release 时记录 no-send QVI 候选。启动器拒绝 private、execution、control_socket、内联 `model_release`、非 false 的交易能力、缺 runlog；
- `mm-real-run` + `mm-real@.service`：运行 `real`，经用户单独授权后启动；当前可选 SHA-bound `model_release_file` 静态模式或另外获批的 `model_lifecycle` adaptive 模式（必须具备 upgrade、own_orders 和实例内模型保存），并要求真实私有 feed、execution、durable-before-send 和完整生产准入。凭据来自 `/etc/mm/<instance>.env`（mode 0600）；模型自动学习不等于自动取得真实交易权限；
- `mm-learner@.service`：同一配置的 `learner-evidence` 入口，独立用户 `mm-learner`（Trader 的组内成员，只读其运行目录），自己的状态目录 `/var/lib/mm-learner/INSTANCE`（配置里的 `public_learning.directory` 或 `learner_directory` 指向它），无网络、无凭据、有内存与 CPU 上限；被杀或 OOM 不影响 Trader。先建用户：`sudo useradd --system --gid mm --home-dir /var/lib/mm-learner --shell /usr/sbin/nologin mm-learner`；
- `mm-watchdog-run` + `mm-watchdog@.service`：独立 fenced watchdog，紧急接管后只能 cancel/reduce/reconcile，不可 post/amend，使用独立 emergency WAL；
- `mm-mkconfig.py`、`mm-preflight.sh`、`mm-report.py`、`mm-shadow-stop`、`mm-real-stop`、`mm-watchdog-stop`。

不再安装 `mm-sim`/`account-economics`、第二套 Shadow 或 `RUNTIME_BOUNDARIES.md`。**当前没有经核验的完整联合 Release，也没有已经完整交付的 Real + watchdog 安装/接管链**；安装成功不等于完整 QVI Shadow，更不能开启真实资金。

### 当前 Shadow 安装步骤

非生产开发可在 macOS 用 `cargo zigbuild --locked --release --target x86_64-unknown-linux-gnu -p exchange-connectors`（及 `--no-default-features --features offline-tools --bin exchange-offline`）或在兼容 Linux 开发环境产出二进制。以下开发安装流程不替代生产发布验收：

```sh
sudo useradd --system --home-dir /var/lib/mm --shell /usr/sbin/nologin mm
sudo deploy/bin/mm-install.sh --no-build --target-dir <DIR>
sudo systemctl daemon-reload
sudo deploy/bin/mm-preflight.sh --bin /opt/mm/current/bin/exchange-connectors --offline-bin /opt/mm/current/bin/exchange-offline --gb-per-instance 30
sudo -u mm mkdir -m 0750 /var/lib/mm/binance-SOLUSDC
sudo -u mm /opt/mm/current/bin/exchange-connectors --venue binance --environment live --symbol SOLUSDC \
  query instruments --state-dir /var/lib/mm/binance-SOLUSDC > /tmp/instruments.json
sudo -u mm /opt/mm/current/bin/mm-mkconfig.py --venue binance --symbol SOLUSDC --instruments /tmp/instruments.json \
  --rules-refresh-ms "$RULES_REFRESH_MS" --rules-valid-for-ms "$RULES_VALID_FOR_MS" \
  --transport-drain-ms "$TRANSPORT_DRAIN_MS" --server-uncertainty-ms "$SERVER_UNCERTAINTY_MS" \
  --exclusive-request-scopes \
  --example /opt/mm/share/examples/binance-shadow.json --out /var/lib/mm/binance-SOLUSDC
printf 'VENUE=binance\nSYMBOL=SOLUSDC\nENVIRONMENT=live\n' | sudo tee /etc/mm/binance-SOLUSDC.env
sudo systemctl enable --now mm-shadow@binance-SOLUSDC
```

交易对是示例。必须在账户/区域允许访问 Binance 的主机运行；451/403 是阻断，不得改域名绕过。合约/额度以真实 `exchangeInfo` 为准。手续费：默认 `fee_schedule=null`；带模型成交的 Release 需要同一合约费率表时，用 `mm-mkconfig.py --maker-fee-millibp N --taker-fee-millibp N` 写入，费率表 `source` 标明"运维声明的 Shadow 假设，不是账户费率"；Real 必须改用账户 `commissionRate`。

运行配置生成命令前，明确设置 `RULES_REFRESH_MS` 与 `RULES_VALID_FOR_MS`；生成器要求这两个参数，不从模板自动接受规则年龄。`official_rules` 是运维明确选择的本地刷新周期与最大接受年龄，**不是 Binance 承诺的有效期**；刷新周期须至少为 HTTP timeout，最大年龄须严格大于刷新周期加四倍 HTTP timeout。JSON 示例中的 60 秒刷新、120 秒接受年龄仅演示配置形状，使用前按运行风险确认。缺失策略不产生当前规则资格，失败或到期禁止受影响新增风险。规则与服务器时间由独立 worker 经同一 canonical 请求预算获取，原始响应及请求开始时间进入证据。

历史独立原始 Recorder 入口已移除。公开行情、官方规则与服务器时间通过带 canonical 请求账的 Shadow/Real 服务采集，离线训练导出从 Evidence WAL 回放。

公共服务同样必须设置 `public_requests`。生成器要求显式 `TRANSPORT_DRAIN_MS`（已发送请求排空时间上界）、`SERVER_UNCERTAINTY_MS`（本机与服务器时钟不确定度，运行时核验）以及 `--exclusive-request-scopes` 确认全部配置请求范围由该实例独占；共享 IP/账户范围时不得作此确认，应先隔离实际范围。生成器从真实 `rateLimits` 严格重建全部 SECOND/MINUTE/HOUR/DAY 维度、容量与命令成本，并同步 bootstrap 范围，不保留旧模板容量。重复、未知、缺失、零值或溢出限额直接拒绝。示例中的 1000ms 是配置形状示例，不是实测网络或时钟保证；生产必须按主机证据选择输入。

加入模型：`exchange-offline export-training` → `calibrate-release` → `build-release` → `verify-release --dataset … --plan …`（重算校准并重建核对），release 放进实例目录，`config.json` 写 `model_release_file {path, sha256, maximum_bytes}`，重启 unit。首次连接和账户只读核验见[首次连接清单](../examples/BINANCE_FIRST_CONNECT_CHECKLIST.md)。

**QVI 决策 Shadow。** `mm-mkconfig.py` 的默认配置只采集数据：它有意不填 `T/g` 或风险假设。要观察条件 Maker 选择，先离线冻结并验证诊断 release，再为决策运行准备**新实例及新 WAL**。保留 `private=false`，不配置 `execution` 或 `control_socket`，两处 transport capabilities 全为 `false`。`core.mandate` 必须填写显式的无发送评估参数：绝对 `expires_ns` 与 `release.artifact.expires_ns` 相同，`exit_policy` 为该 release 的处置身份，方向、总暴露、持仓期限和暴露时间均有界。若 release 带 `artifact.joint.law.path_risk`，直接匹配其中的 `mandate` 和 `initial_cash_product_atoms`（后者对应 `core.initial_cash`）；不要通过修改已验证 release 或沿用旧 WAL 使其“匹配”。这些是假定的评估范围，不是账户许可。启动后仍须有真实且新鲜的规则、请求额度、服务器时钟和官方标记；当 Funding 未由模型覆盖时，时钟证明须覆盖 T，且 T 早于下一结算。核对 runlog 中同一个 `artifact_hash`、`expires_ns`、`exit_policy_identity` 下的基准、候选计划、配对区间和 `send_authorized=false`。`scheduled_review_ns` 是实际安排的绝对复核时刻；定时触发时用 `prior_review_ns` 和 `review_lateness_ns` 区分到期复核与事件抢先触发。缺少可比较的有界结果时，Keep 或拒绝是有效输出，但不是 P4 已通过的证据。

### 生产不可变发布

在与目标服务器 CPU/ABI 相容的 GNU Linux 构建机运行（`VERSION` 必须是已安装并批准的精确 Rust 版本，需同工具链的 `llvm-tools`）：

```sh
deploy/bin/mm-release-build.sh --out /absolute/build-output --toolchain VERSION --model-release /absolute/model-release.json
# 将输出的 <sha> 整个目录传到目标机；保持其目录名。
deploy/bin/mm-release-install.sh --release /absolute/upload/<sha>
# 人工完成旧 Real 撤单、核账及退出，停止所有 mm units 后：
deploy/bin/mm-release-install.sh --release /absolute/upload/<sha> --switch
sudo systemctl daemon-reload
```

macOS 等开发机构建相同 GNU Linux 产物时，先在专用工具目录准备精确 Rust 版本、该版本的目标标准库和 `llvm-tools`、Zig、cargo-zigbuild。无需修改全局默认工具链。显式交叉命令为：

```sh
deploy/bin/mm-release-build.sh --out /absolute/build-output --toolchain VERSION \
  --cross-zig --target x86_64-unknown-linux-gnu --glibc-version 2.39 \
  --target-dir /absolute/linux-target --model-release /absolute/model-release.json
```

`2.39` 仅是已审计 Ubuntu 24.04 主机的实际 glibc；其他主机须先只读核验，不能把它作为通用默认值。脚本使用 `--locked --offline`，依赖必须已按 Cargo.lock 缓存。构建拒绝未提交或未跟踪源码，构建结束再次核对提交和工作树。`target_triple` 保持标准 Rust triple；Zig 的 glibc 后缀单独记录在 `build-provenance.json`，连同 host、Zig/cargo-zigbuild 版本一起被 manifest 覆盖。`abi.json` 从实际两份 ELF 读取 SHA、CPU、动态加载器、全部共享依赖及版本要求，并拒绝超过声明 glibc 上限的符号。

manifest 覆盖全部二进制、启动器、systemd、构建/ABI 记录与可选模型。安装在锁内核验 SHA 目录、完整文件集合、无链接/特殊文件、可执行位、模型 SHA 和实际 ELF 架构；临时目录拷贝后再核验、fsync、原子发布。已存在的版本也重新检查每个文件，绝不覆盖。禁止活动服务期间切换。ABI 符号检查没有执行目标程序，也未证明目标主机具备全部依赖库；运行、最新模型资格和完整 Shadow 仍须目标机验收。省略 `--model-release` 会明确记录 `model_release_sha256=null`，不能把这类代码产物宣称为完整模型发布或完整 Shadow 验收。

### Real 启动授权文件

`/etc/mm/<instance>.authorization.json` 必须为 root 或服务用户控制的普通文件，禁止组/其他用户写入。启动器通过同一 no-follow 文件描述符检查权限并限长读取，拒绝重复、缺失或未知授权字段；配置也须为同等权限的普通文件，SHA 与作用域由同一份已读配置字节计算。启动器把已批准 SHA 传给 Rust 的必填 --approved-config-sha256；Rust 对同一 no-follow 描述符读到的字节先核对 SHA，再解析，拒绝启动器检查后的替换。人工批准后填写以下字段；脚本不会生成授权或默认预算：

- `schema`: `mm-real-authorization-v1`；`approved_by` 为真实批准者。
- `approved_at`、`expires_at`: 带 UTC offset 的 ISO 8601 时间，启动时必须处于有效区间。
- `config_sha256`、`binary_sha256`: 实际配置和当前 `exchange-connectors` 文件的 SHA-256，升级后重新批准。
- `scope`: 对象，且仅包含 `venue`、`environment`、`symbol`、`account`、`exit_policy`，全部与环境及配置一致。

启动许可有效期不能替代 Core 经营合同的绝对 `expires_ns=T`。资本/损失/方向/持有期限/终端 g 等由完整配置哈希及 Core 风险门绑定，运行中遵守 T；授权文件不是当前账户费率/权限证据。Real 不自动重启。Shadow 配置硬拒绝执行能力，并清除 `BINANCE_API_KEY/SECRET` 环境变量。

### Real 安装步骤（仅在用户明确授权后）

Real 实例需单独配置、单独启动，且只在账户/交易对/资金/风险/退出政策已获用户额外明确批准后运行：

```sh
sudo -u mm mkdir -m 0750 /var/lib/mm/binance-BTCUSDC-real
sudo cp /etc/mm/real.env.example /etc/mm/binance-BTCUSDC-real.env
sudo chmod 0600 /etc/mm/binance-BTCUSDC-real.env
# 编辑 /etc/mm/binance-BTCUSDC-real.env，填入 BINANCE_API_KEY / BINANCE_API_SECRET
# 编写 /var/lib/mm/binance-BTCUSDC-real/config.json，包含 model_release_file 与 execution
# 创建上述单独批准的 authorization.json 后才可人工启动 Real。
sudo systemctl start mm-real@binance-BTCUSDC-real
```

首单前务必：查询真实有符号 Maker/Taker 费率并与版本化合同核对、账户规则、权限与预算；建立 Binance `countdownCancelAll`；核验 deadman/watchdog；确认 WAL/durable-before-send。没有真实账户核验不得开启新增风险。

### Watchdog 安装步骤

独立 fenced watchdog，紧急接管后只能 cancel/reduce/reconcile：

```sh
sudo systemctl enable --now mm-watchdog@binance-BTCUSDC-real
```

默认不设监控时限；只有明确的人工短时诊断才设置 `MM_WATCHDOG_SECONDS`。Rust Watchdog 自行创建或恢复成对的 emergency WAL，启动脚本不会预填空文件。它使用独立 emergency WALs（`/var/lib/mm/binance-BTCUSDC-real/emergency/`），不能续期 primary 的 dead-man，也不能扩大敞口或启动第二策略。

Real 与 watchdog 启动器均核验同一不可变 Linux release 的完整 manifest，以及授权文件绑定的配置、二进制与账户/市场/退出身份。Watchdog 允许已过风险启动期限的原始授权继续履行既有保护责任；这不允许主进程重新新增风险。运行中 readiness 还要求两个进程的实际 executable SHA 相同，旧 heartbeat schema 不接受。独立低频 worker 每个 lease 的三分之一检查 primary WAL 是否仍在接管记录上限内及 emergency 存储可写性；检查证明最多保留一个 lease，从检查开始计时。超界、失败或过期会撤销 readiness，100ms 租约监控线程不执行全 WAL 扫描。该本地检查只证明观察时可接管，未来磁盘故障、网络可达性与真实撤单结果仍需实际证据。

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

## 部署目录合同（最终）

```
/opt/mm/releases/<sha>/bin/          不可变发布内容（manifest SHA 命名）
/opt/mm/current                      原子 symlink -> releases/<sha>/
/etc/mm/<instance>.env               凭据（mode 0600，mm 所有，不入 Git/日志）
/var/lib/mm/<instance>/config.json   实例配置（含 model_release_file）
/var/lib/mm/<instance>/status.sock   只读状态 Socket（mm status/monitor）
/var/lib/mm/<instance>/control.sock  控制 Socket（Real 仅高权限，Shadow 不开放）
/var/lib/mm/model/release.json       经核验的模型 Release
/var/lib/mm/state/<instance>/        耐久 WAL + 检查点
/var/lib/mm/logs/{rolling,incidents,reports}/  60 秒 Debug / 事故证据 / 报告
```

## 最终部署交付完成条件

`mm-install.sh` 或其唯一替代物（已不再安装 `mm-sim`、第二套 Shadow 和 `RUNTIME_BOUNDARIES`）还需要：能安装不可变二进制、单 Shadow、受权 Real 与受限 watchdog，能安全停止/恢复，能输出实际延迟、资金和事故状态。**直到代码和目标服务器都满足，部署状态仍是 NotVerified。**

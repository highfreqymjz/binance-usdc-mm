# 公开行情影子服务与普查采集：Linux 服务器运行手册

## 结论先行

- 这里只部署两样东西，都**只读公开行情**：
  1. **影子服务**（`mm-shadow@<实例>.service`）：`exchange-connectors serve`，`private=false`，没有 `execution`、`control_socket`。它不读凭据，不可能发单。分两种，`mm-shadow-run` 按配置区分：
     - **录制影子**（默认）：没有 `model_release`/`model_release_file`，所有下单能力为 false，没有 `fee_schedule`。只收行情、写 WAL，不算决策。`mm-mkconfig.py` 生成的就是这种。
     - **模型决策影子**（`"decision_shadow": true`）：装一个模型发布包（`model_release_file`，放在实例目录里，按 sha256 校验），收同样的公开行情，按发布包自己的复核时间算出策略的提议（Proposal），写进 runlog（`shadow_proposal`：选择、价值、相对不新增风险基线的优势、复核时间、计算耗时）。提议只在一份发布包拷贝上计算，内核里不准备任何命令；服务的配置校验拒绝 `decision_shadow` 与私有流、`execution`、`control_socket` 同时出现。合约（`binding.contract` 和 `core.contract`）必须是发布包构建时的那个（含手续费表和能力位，否则装包时报 `release contract identity mismatch`），这些能力位在没有 `execution` 时不会让任何东西发出去。发布包作为一条 core WAL 记录写入，`maximum_record_bytes` 要大于它（合成测试包约 6.8 MB，测试里设 16 MiB）。端到端证据：`driver_e2e_tests::e2e_decision_shadow_proposes_and_never_writes_unverified_live`（本地替身，合成发布包：产生提议，替身没收到任何签名请求或写请求）。**从“提议”到“成交”不在影子里模拟**：影子始终从空仓无挂单的状态决策。
  2. **普查采集**（`mm-census@<交易所>.service`）：`tools/market-census/collect.py`，只调公开 REST。
- **任何需要账户的部署都不在本文范围内**，也没有对应的单元文件或脚本。包装脚本 `mm-shadow-run` 发现配置不是公开只读就拒绝启动（退出码 78，不自动重启）。
- 最短路径（一台干净的 x86_64 或 aarch64 Linux，systemd，root 权限）：

```sh
# 1. 工具链与构建（普通用户）
sudo apt-get install -y build-essential git python3 chrony curl     # Debian/Ubuntu；其它发行版装同名包
curl --proto '=https' -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
. "$HOME/.cargo/env"
git clone <本仓库地址> mm && cd mm
cargo build --locked --release -p exchange-connectors
# 2. 专用用户与安装（不会启用或启动任何单元）
sudo useradd --system --home-dir /var/lib/mm --shell /usr/sbin/nologin mm
sudo deploy/bin/mm-install.sh --no-build
sudo systemctl daemon-reload
# 3. 上线前自检（全部 PASS 才继续；在仓库目录里运行）
sudo deploy/bin/mm-preflight.sh
# 4. 一个影子实例：先存合约规则，再生成配置
sudo -u mm mkdir -m 0750 /var/lib/mm/kraken-PF_XBTUSD
sudo -u mm /opt/mm/bin/exchange-connectors --venue kraken --environment live --symbol PF_XBTUSD \
  query instruments --state-dir /var/lib/mm/kraken-PF_XBTUSD > /tmp/kraken-instruments.json
sudo -u mm /opt/mm/bin/mm-mkconfig.py --venue kraken --symbol PF_XBTUSD \
  --instruments /tmp/kraken-instruments.json \
  --example /opt/mm/share/examples/kraken-shadow.json --out /var/lib/mm/kraken-PF_XBTUSD
printf 'VENUE=kraken\nSYMBOL=PF_XBTUSD\nENVIRONMENT=live\n' | sudo tee /etc/mm/kraken-PF_XBTUSD.env
sudo systemctl enable --now mm-shadow@kraken-PF_XBTUSD
# 5. 普查
sudo systemctl enable --now mm-census@kraken
# 6. 看状态、带回结果
systemctl status mm-shadow@kraken-PF_XBTUSD
sudo -u mm /opt/mm/bin/mm-report.py /var/lib/mm/kraken-PF_XBTUSD --bin /opt/mm/bin/exchange-connectors --pack --out /tmp/report-xbt
```

- Binance 路径**从未连过实网**（`examples/binance-shadow.json` 也是）。启用 Binance 实例前，先按 `examples/BINANCE_FIRST_CONNECT_CHECKLIST.md` 第一部分（公开只读）逐项核对，见下文“Binance 第一次连接”。

## 1. 适用范围

| 包括 | 不包括 |
|---|---|
| 公开行情影子运行：Kraken Futures（已在实网跑过 12 分钟到数小时）、Binance USDⓈ-M（未经实网验证） | 任何需要 API key 的东西：私有流、对账、下单、撤单、deadman、watchdog |
| 公开行情普查采集与离线分析 | 训练、模型发布、控制口 |
| 结果打包带回（不含 WAL 原文） | 跨机器复制 WAL、远程告警平台 |

## 2. 安装工具链并构建

- 需要：Rust stable（仓库声明的最低版本是 1.94）、C 编译器（`aws-lc-rs` 要用）、`git`、`python3 ≥ 3.9`（普查、mm-mkconfig、mm-report、包装脚本都用它，只用标准库）、`chrony`（时间同步，见第 4 节）。
- 构建用普通用户，不要用 root：

```sh
cargo build --locked --release -p exchange-connectors
```

  `--locked` 保证用仓库里的 `Cargo.lock`，不会悄悄换依赖版本。产物在 `target/release/exchange-connectors`（设了 `CARGO_TARGET_DIR` 就在那下面）。
- `deploy/bin/mm-install.sh` 也能替你构建（不带 `--no-build` 时），但它拒绝以 root 身份构建。常用做法是先构建，再 `sudo deploy/bin/mm-install.sh --no-build`。
- `mm-install.sh --dry-run` 只打印要执行的每条命令，不改任何东西。它：
  - 安装二进制、包装脚本、工具、两个影子示例配置、首次连接清单、普查采集器和两个 systemd 单元（路径按 `--prefix`、`--state-root`、`--config-dir`、`--user` 改写）；
  - 只在目录不存在时创建 `/etc/mm`、`/var/lib/mm`、`/var/lib/mm/census`；
  - 不覆盖 `/etc/mm` 和 `/var/lib/mm` 里已有的任何文件，不删除任何东西；
  - 不执行 `systemctl enable/start/restart`，最后打印下一步命令；
  - 写 `/opt/mm/share/VERSION`（提交号、二进制 sha256、安装时间）。

## 3. 上线前自检（`mm-preflight.sh`）

```sh
cd /path/to/mm && sudo deploy/bin/mm-preflight.sh --state-root /var/lib/mm --instances 1
```

- 在仓库目录里运行：`smoke` 要用仓库的 `scripts/smoke.sh` 和 `examples/`，以及构建目录里同时生成的 `account-economics`。默认的二进制是 `target/release/exchange-connectors`（`sudo` 会清掉 `CARGO_TARGET_DIR`，用了别的构建目录就加 `--bin <目录>/release/exchange-connectors`）。
- 用 `sudo` 运行，但脚本不会以 root 身份执行仓库里的任何东西：root 只用来读系统状态和切换用户。`smoke` 降到调用 `sudo` 的那个用户执行；`wal-bench` 降到服务用户（`--user`，默认 `mm`）执行，并优先用已安装的二进制（`--prefix`，默认 `/opt/mm`），它只在 `/var/lib/mm` 下建一个临时目录，测完删掉。直接以 root 登录运行时 `smoke` 会报 FAIL，请改用 `sudo` 或加 `--skip-smoke`。不用 `sudo` 运行时两项都以当前用户执行，这时当前用户要对 `--state-root` 可写。

逐项输出 `PASS` / `FAIL`，任一项 FAIL 退出码为 1：

| 项 | 判定 |
|---|---|
| `time` | 有 `chronyc`：`Leap status` 为 `Normal` 且 `System time` 偏差 ≤ 0.1 s。没有 chrony：`timedatectl` 的 `NTPSynchronized=yes`（这时看不到偏差，建议装 chrony） |
| `disk` | `--state-root` 所在盘剩余 ≥ 每实例需求 + `--census-gb`（默认 2 GiB）。每实例需求：给了 `--config FILE`（每个实例的 `config.json` 各给一次）就按该配置自己的上限算（`maximum_core_wal_bytes` + `maximum_evidence_wal_bytes` + 2 × `archive_retention.maximum_bytes` + `runlog.maximum_total_bytes`，向上取整到 GiB），缺任一上限即 FAIL；没给就按 实例数 × `--gb-per-instance`（默认 70 GiB，示例配置的上限）。依据和东京服务器的取值见第 11 节 |
| `fds` | 硬上限 ≥ 4096，`fs.file-max` ≥ 65536（单元里另设 `LimitNOFILE=65536`） |
| `python3` | ≥ 3.9 |
| `smoke` | 在仓库目录以调用者身份跑 `scripts/smoke.sh BIN`（离线，合成数据）。需要仓库和同目录下的 `account-economics` 二进制；`--skip-smoke` 可跳过 |
| `wal-bench` | 以服务用户身份，在 `--state-root` 这块盘上用服务自己的 WAL 写入路径写 `--bench-records`（默认 10 万）条记录，每秒记录数必须 ≥ `--require-records-per-s`（默认 6400） |

关于 `wal-bench`：

- 它是 `exchange-connectors` 的离线子命令，不联网。每条“记录”和服务一样写一条 evidence 记录加 3 条 core 记录，按配置做组提交（默认 1024 条或 5 ms 一次 fsync），core 的每次 fsync 之前先把 evidence fsync（与服务的发送前落盘顺序相同），按 64 MiB 分段。默认记录大小对应实测 PF_XBTUSD 的平均帧（evidence 约 443 字节、core 约 177 字节）。
- 输出 JSON：`records_per_s`、`commit_latency_ms`（有 fsync 的那些步骤的 p50/p99/最大值）、`fsyncs`、各自字节数和段数。测完删除自己建的临时目录。
- 也可以直接用某个实例的配置：`exchange-connectors --venue kraken --symbol PF_XBTUSD wal-bench --dir /var/lib/mm --config /var/lib/mm/kraken-PF_XBTUSD/config.json`。
- 门槛 6400 条/秒是实测突发（2 500 到 3 200 条/秒，中位数约 900 条/秒）的两倍。笔记本（macOS）上的数字不能代表服务器的盘，必须在目标盘上测。

## 4. 时间同步

- **要求**：系统时钟由 NTP 持续同步，偏差在 0.1 秒以内；运行期间不要发生大的跳变。
- **为什么**：
  - 服务用单调钟计时，每轮比较单调钟和墙钟。两者推进相差超过 `clock_jump.maximum_skew_ms`（2000 ms），就按时钟跳变处理：丢弃积压、盘口失效并重订阅、写 `clock_jump` 告警（见第 15 节）。
  - `evidence-report` 和 `mm-report` 用交易所时间戳和接收时间估算延迟，时钟不准会让这些数字失真。
  - 以后接 Binance 账户时，启动会检查本机比服务器快不超过 1 秒（本文范围外，但同一台机器最好现在就满足）。
- **建议配置**（chrony）：`/etc/chrony/chrony.conf` 里保留发行版默认的服务器池，`makestep 1 3`（只在启动后前 3 次更新允许步进，之后只平滑调整），`systemctl enable --now chrony`。
- **检查**：

```sh
chronyc tracking            # Leap status : Normal；System time 偏差远小于 0.1 s
chronyc sources -v          # 至少一个源前面是 ^*
timedatectl                 # System clock synchronized: yes；NTP service: active
```

## 5. 目录布局

| 路径 | 内容 | 谁写 |
|---|---|---|
| `/opt/mm/bin/` | `exchange-connectors`、`mm-shadow-run`、`mm-shadow-stop`、`mm-mkconfig.py`、`mm-report.py`、`mm-preflight.sh` | mm-install |
| `/opt/mm/share/examples/` | `kraken-shadow.json`、`binance-shadow.json`、首次连接清单、`examples/README.md` | mm-install |
| `/opt/mm/share/deploy/README.md`、`/opt/mm/share/VERSION` | 本文；安装的提交与 sha256 | mm-install |
| `/opt/mm/census/` | 普查采集器（`tools/market-census` 的副本） | mm-install |
| `/etc/systemd/system/mm-shadow@.service`、`mm-census@.service` | 单元文件 | mm-install |
| `/etc/mm/<实例>.env` | `VENUE`、`SYMBOL`、`ENVIRONMENT`（可选 `TAIL_POLICY`） | 你 |
| `/etc/mm/census-<交易所>.env` | 可选：`CENSUS_HOURS`、`CENSUS_ARGS` | 你 |
| `/var/lib/mm/<实例>/` | 一个影子实例的全部状态，例如 `kraken-PF_XBTUSD`（见下表） | 服务 |
| `/var/lib/mm/census/<交易所>/` | 普查数据 | 采集器 |

一个实例目录里：

| 文件 | 说明 |
|---|---|
| `config.json` | mm-mkconfig 生成，所有路径都指向本目录 |
| `core.wal`、`core.wal.seg000NNN`、`core.wal.ckpt…` | 内核 WAL 段与检查点（恢复用，不要手动删改） |
| `evidence.wal`、`evidence.wal.seg000NNN` | 原始行情证据 WAL |
| `archive/` | 已封存、已被检查点覆盖的段，受 `archive_retention` 上限约束 |
| `runlog/` | 诊断日志（可丢弃，恢复时不读） |
| `alerts.jsonl` | 告警，每行一个 JSON |
| `report.json`、`reports.ndjson` | 最后一次退出报告；历次报告 |
| `stop` | 停机请求文件（mm-shadow-stop 写，下次启动时 mm-shadow-run 删） |
| `compliance_halt.json` | 只在交易所以 451/403 拒绝服务时出现，见第 15 节 |
| `quarantine/` | 只在用 `repair-torn` 修过撕裂尾部时出现 |

单元以专用用户 `mm` 运行，只对本实例目录可写（`ReadWritePaths`），其余是只读文件系统（`ProtectSystem=strict`），另有 `NoNewPrivileges`、`PrivateTmp`、`ProtectHome`、`PrivateDevices`、`ProtectClock`、`RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK`、空 `CapabilityBoundingSet` 等。

## 6. 生成配置（`mm-mkconfig.py`）

```sh
sudo -u mm /opt/mm/bin/exchange-connectors --venue kraken --environment live --symbol PF_LINKUSD \
  query instruments --state-dir /var/lib/mm/kraken-PF_LINKUSD > /tmp/instruments.json
sudo -u mm /opt/mm/bin/mm-mkconfig.py --venue kraken --symbol PF_LINKUSD --instruments /tmp/instruments.json \
  --example /opt/mm/share/examples/kraken-shadow.json --out /var/lib/mm/kraken-PF_LINKUSD
```

- 输入是 `query instruments` 存下的 JSON（带 `status`/`payload` 的外层，也接受裸的 REST 响应）。外层的 `status` 不是 200、交易所或环境不对就拒绝。
- 从交易所自己的合约规则精确推出 `units` 和 `limits`（`binding` 和 `core` 两处），不经过浮点：
  - Kraken：`tickSize` → 价格小数位和 tick；`contractValueTradePrecision` → 数量小数位（lot 1）；`maxPositionSize` → `max_quantity`；`contractSize` → 合约乘数。
  - Binance：`PRICE_FILTER`、`LOT_SIZE`、`MIN_NOTIONAL`（`MARKET_LOT_SIZE` 的 `stepSize` 必须和 `LOT_SIZE` 相同），与服务的 `binance_protocol::metadata::compile` 同一规则；另外按 `rateLimits` 改写 `x-mbx-*` 预算维度的容量，没有对应条目的维度保留示例值并提示。
  - 两个交易所：价格小数位加数量小数位大于示例的 `money_decimals`（4）时，把 `money_decimals` 提高到两者之和，`initial_cash` 按同一金额换算。服务要求金额精度能精确表示价格乘数量，否则拒绝启动；2026-11-12 的 Kraken 合约列表里 197 个 PF_ 永续中有 93 个属于这种情况（例如 tick 0.00001、整张合约）。
- 拒绝（退出码 2，不写文件）：合约不存在或出现多次；Kraken 不是 `tradeable`、`suspended`、`isExpired`、不是 `flexible_futures`、不是 `PF_` 永续（带 `lastTradingTime` 的 `FF_` 定期合约也是 `flexible_futures`，服务不接受）、`contractValueTradePrecision` 为负（最小单位是 10 张以上的合约，同一列表里有 12 个）；Binance 不是 `TRADING`、不是 `PERPETUAL`、不是 USDC；数值不是精确小数、不在网格上、超过 18 位小数。
- 示例和输出都必须是公开只读配置（`private=false`；没有 `execution`、`control_socket`、`model_release`、`fee_schedule`；所有 capabilities 为 false），否则拒绝。
- WAL、stop 文件、runlog、告警文件的路径都放在 `--out` 下。`mandate.provenance` 记录规则文件的 sha256。
- 已有 `config.json` 时拒绝，除非加 `--replace`。注意：已有 WAL 的实例换了合约规则，`--resume` 会因绑定不一致而拒绝，那就该换一个新目录。
- 仓库里的离线测试证明生成的配置能通过服务自己的校验（`config.validate()` 和恢复时用的 `instrument::validate`）。

## 7. Binance 第一次连接

**Binance 路径未经实网验证。**`examples/binance-shadow.json` 的网格是占位值，必须用 mm-mkconfig 按 exchangeInfo 重写。

1. 先不要启用 `mm-shadow@binance-…`。以 `mm` 用户手动做 `examples/BINANCE_FIRST_CONNECT_CHECKLIST.md` **第一部分（公开只读）** 的 P1–P6，`--state-dir` 用实例目录：
   - P1 `query server-time`（同时看第 4 节的时钟）；
   - P2 `query instruments > info.json`，逐项核对表格；这份 `info.json` 就是 mm-mkconfig 的输入；
   - P3 `query book`、P4 `query mark`；
   - P5 `capture --seconds 120 --reconnects 0`：两条路由的四种流都要出现。然后用 mm-mkconfig 生成的配置里的 `binding` 离线 `replay`，不能有 `BookInvalid`。取出 `binding`：`python3 -c 'import json,sys; json.dump(json.load(open(sys.argv[1]))["binding"], sys.stdout)' config.json > binding.json`；
   - P6 至少 15 分钟的 `capture`，全程没有 `disconnect`。
2. 每一步存档完整输出，记下“通过 / 不通过 / 未做”。任何一项不通过都先停下来交统筹裁决，不要在实网上边试边改。
3. 都通过后再生成配置、写 `/etc/mm/binance-BTCUSDC.env`（`VENUE=binance`、`SYMBOL=BTCUSDC`、`ENVIRONMENT=live`），启用单元。
4. 清单第二部分需要账户，不在本文范围内。

## 8. 安装并启动 systemd 单元

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now mm-shadow@kraken-PF_XBTUSD
sudo systemctl enable --now mm-census@kraken            # 或 mm-census@binance
```

- `mm-shadow@<实例>`：
  - 读 `/etc/mm/<实例>.env` 的 `VENUE`、`SYMBOL`、`ENVIRONMENT`，必须和 `config.json` 的 `binding` 一致；
  - 包装脚本 `mm-shadow-run` 先核对公开只读、路径都在实例目录内；删掉上次停机留下的 `stop`；有 `core.wal` 就带 `--resume`，否则全新启动；退出报告存成 `report.json`；
  - `Restart=on-failure`：出错或被杀后 30 秒重启，间隔逐次增长到 10 分钟（需要 systemd 254 以上，旧版本固定 30 秒）；30 分钟内最多 5 次，超过后单元停在 failed，`systemctl reset-failed` 后才能再启动；
  - 退出码 3（`compliance_halt.json`）、75（行情流因交易所限速停止：HTTP 418，或 `Retry-After` 超过 1 小时）和 78（配置被拒）不重启。
- `mm-census@<交易所>`：
  - 运行 `collect.py --venue <交易所> --hours ${CENSUS_HOURS} --out /var/lib/mm/census $CENSUS_ARGS`，默认 120 小时；
  - `systemctl stop` 发 SIGTERM，采集器做完当前请求、保存 `state.json` 后退出，同一输出目录可续跑；
  - 收到 HTTP 451 时以退出码 3 退出，不自动重启（`RestartPreventExitStatus=3`）；
  - 数据量与分析方法见 `/opt/mm/census/README.md`。

## 9. 怎么看状态

```sh
systemctl status mm-shadow@kraken-PF_XBTUSD           # active (running)；看最后几行日志
journalctl -u mm-shadow@kraken-PF_XBTUSD -f           # 包装脚本的输出与退出报告
tail -f /var/lib/mm/kraken-PF_XBTUSD/alerts.jsonl     # 告警
ls -l /var/lib/mm/kraken-PF_XBTUSD/runlog/            # 诊断日志
du -sh /var/lib/mm/kraken-PF_XBTUSD/{.,archive}       # 磁盘
sudo -u mm /opt/mm/bin/mm-report.py /var/lib/mm/kraken-PF_XBTUSD --out /tmp/r && head -20 /tmp/r/summary.md
journalctl -u mm-census@kraken --since -1h | grep progress   # 普查每 10 分钟一行进度
```

- 正常运行时 `alerts.jsonl` 只有一条启动时的 `halt reconciliation_required`（公开影子没有账户，永远不会“对账”），停机时再加一条 `halt shutdown_requested`。其它告警都要看（第 15 节）。
- `mm-report.py` 不带 `--bin` 时只读 runlog、告警和文件大小，很快；带 `--bin` 会读完整的 WAL，长时间运行后要几分钟。

## 10. 怎么停，重启后会怎样

- **停**：`sudo systemctl stop mm-shadow@<实例>`。`ExecStop` 调 `mm-shadow-stop`：写 `stop` 文件，最多等 90 秒让服务自己干净退出（`TimeoutStopSec=120`）。等不到时 systemd 终止进程，这算异常退出。也可以手动 `touch /var/lib/mm/<实例>/stop`，服务干净退出后单元变成 inactive，不会被自动拉起。
- **再启动**：`sudo systemctl start mm-shadow@<实例>`。`mm-shadow-run` 删掉 `stop`，带 `--resume` 沿用原来的两个 WAL。
- **干净停机和异常退出的区别**按 `examples/README.md` 的“停机后重启（`--resume`）”一节，这里不重复：
  - 上次干净停机：纯公开模式启动时立即清除 `shutdown_requested`，不告警，runlog 记 `resume_after_clean_stop cleared=1`。
  - 崩溃、被杀、出错退出：halt 保持锁存，另发 `unclean_restart` 告警，runlog 记 `resume_after_unclean_stop`。影子模式不交易，这条告警的意义是“这段数据中间有一次非正常中断”。
  - 撕裂的最后一条记录（写到一半被杀）：默认 `strict` 拒绝启动，见第 15 节。

## 11. 磁盘估算

实测（Kraken 公开行情，2026-11-11，三个合约并行 12 分钟，本机 macOS）：

| 合约 | 12 分钟记录数 | core WAL | evidence WAL | 按 12 分钟外推一天 |
|---|---|---|---|---|
| PF_XBTUSD | 642 786（约 64 万） | 342 MB | 285 MB | core 约 41 GB，evidence 约 34 GB |
| PF_ZECUSD | 约 18 万 | 按每条约 530 / 450 字节估：约 96 MB | 约 80 MB | core 约 11 GB，evidence 约 10 GB |
| PF_LINKUSD | 31 805（约 3 万） | 16.8 MB | 14.4 MB | core 约 2.0 GB，evidence 约 1.7 GB |

- 按全天平均流量估，PF_XBTUSD 约**每天 35 GB core WAL 加 29 GB evidence WAL**。上表的 12 分钟外推偏高，规划时按较大的那个数。
- 每条记录的平均大小：core 约 530 字节（每条行情约 3 条 core 记录），evidence 约 450 字节。
- 一个实例**稳态最多占用**：

| 部分 | 上限（示例配置） |
|---|---|
| 原位 core WAL（含检查点） | `maximum_core_wal_bytes` = 2 GiB |
| 原位 evidence WAL | `maximum_evidence_wal_bytes` = 2 GiB |
| `archive/` | 每个 WAL `archive_retention.maximum_bytes` = 32 GiB，两个共 64 GiB |
| runlog | `runlog.maximum_total_bytes` = 256 MiB |
| 合计 | 约 68.3 GiB，自检默认按 70 GiB 一个实例 |

- 到上限后删除最旧的归档段，每次删除写 runlog `archive_pruned`。core 段删除前要有足够的有效检查点，否则不删（`archive_prune_withheld`）。按 PF_XBTUSD 的速度，32 GiB 归档大约保留 1 天的 core 和 1 天多的 evidence。要保留更久，调大 `archive_retention.maximum_bytes`（每个 WAL 单独计），或者启用压缩。
- **压缩钩子**：在 `config.json` 里设

```json
"archive_compression": {"command": ["/usr/bin/gzip", "-f"], "timeout_ms": 120000}
```

  每个新归档的段交给这个命令离线压缩（不经 shell，单独线程，超时 kill）。实测 `gzip -6` 对 PF_XBTUSD 的一个 64 MiB 段：core 压到 1/3.3，evidence 压到 1/4.2。归档上限按压缩后的文件计。全量重放前要先解压回原名；`evidence-report` 不读压缩的段，会在 `not_read` 里列出它们。
- 普查：30 个合约 5 天约 0.6 GB（见 `tools/market-census/README.md`），采集器在剩余空间低于 `--min-free-gb`（默认 2 GB）时自动停止。

### 东京服务器（58 GB 盘，约 51 GB 空闲）的容量计划

示例配置每个 WAL 的归档上限是 32 GiB，单实例稳态 68.3 GiB，放不进这台机器，所以那里**不能用默认的 70 GiB 准入**，而是把实例配置的上限调小，再让自检按配置算：

- Binance BTCUSDC 公开行情流量（实测，本机录制 `server-bn/bn-20261113-05`，一小时）：`/public` 路由 1 169 501 帧（depth@100ms + bookTicker），`/market` 路由 58 861 帧（aggTrade + markPrice），合计约 123 万帧/小时，约 2 950 万帧/天（平均约 340 帧/秒）。
- 每帧的 WAL 字节数还没有在 Binance 上实测。按上表 Kraken 的实测均值（core 每帧约 3 条 × 530 字节，evidence 约 450 字节，约 2 KB/帧）估，单实例约 **每天 59 GB 未压缩**；加 USDT 参考流后更多（USDT 流的帧率本机没有录制，未知）。所以一天的归档在这台机器上存不下，归档只做“最近几小时”的滚动保留，长期证据靠普查录制（压缩后传回）。上线后第一个 10 分钟用 `du -sh <实例>/{.,archive}` 实测，替换这里的估计。
- 建议的每实例上限：原位 core 2 GiB + evidence 2 GiB，`archive_retention.maximum_bytes` = 8 GiB（每个 WAL，开 `archive_compression` gzip），runlog 256 MiB，合计 20.25 GiB → 自检按 21 GiB。
- 普查录制：每天约 10–17 GB（统筹给的数，按最大值），在本机只留 1 天，确认传回后删除 → `--census-gb 17`。普查采集器自己的 `--min-free-gb` 停机线仍然有效。
- 合计准入 21 + 17 = 38 GiB ≤ 51 GiB 空闲，余量约 13 GiB。命令：

```bash
sudo deploy/bin/mm-preflight.sh --config /var/lib/mm/binance-BTCUSDC/config.json --census-gb 17
```

  第二个实例（例如模型决策影子与录制影子并行）再加一个 `--config`；两个 21 GiB 实例加普查是 59 GiB，超过空闲空间，自检会 FAIL，这时要么把归档上限再降，要么不并行。自检不会跳过磁盘项。

## 12. 告警

- `alerts.file`（mm-mkconfig 设为 `<实例>/alerts.jsonl`）：每行一个 JSON，字段 `kind`、`reason`、`wal_seq`、`venue`、`symbol`、`initial`。`kind` 取 `halt`、`fault`、`overload`、`wal_budget`、`reconciliation`、`stop_exit`、`service_error`、`unclean_restart`、`clock_jump`。启动时打不开这个文件就拒绝启动。
- 可选的告警命令：每条告警写到它的 stdin，不经 shell，第一个元素必须是绝对路径，环境变量只保留 `PATH`，命令失败不影响服务。最简单的是写进系统日志：

```json
"alerts": {"file": "/var/lib/mm/kraken-PF_XBTUSD/alerts.jsonl", "command": ["/usr/bin/logger", "-t", "mm-alert"], "command_timeout_ms": 5000}
```

  然后 `journalctl -t mm-alert -f`。命令在单元的沙箱里运行（只读文件系统、只能写实例目录、只能用 IPv4/IPv6/Unix 套接字）。
- 改了 `config.json` 后要重启实例才生效。

## 13. 打包带回结果（`mm-report.py`）

```sh
sudo -u mm /opt/mm/bin/mm-report.py /var/lib/mm/kraken-PF_XBTUSD \
  --bin /opt/mm/bin/exchange-connectors --pack --out /tmp/report-xbt-$(date -u +%Y%m%d)
scp server:/tmp/report-xbt-*.tar.gz .
```

- 输出 `summary.md`（第一段就是结论：“正常”或“需要关注”以及原因）和 `summary.json`。
- 汇总内容：runlog 各类事件计数（进程启动/退出、连接、断连原因、过载、时钟跳变、trip、检查点、归档事件）、入口延迟（均值、10 秒窗口 p99、最大值、每秒记录数）、WAL/检查点/归档大小和剩余磁盘、告警按类别和是否在预期之内、最后一次 `report.json`。
- 带 `--bin` 时再跑两个离线只读子命令并入结果：
  - `wal-verify`：core WAL 的检查点能否恢复、是否一致。版本不兼容或缺段时它会失败，这时按 `examples/README.md` 的“升级与离线 WAL 工具”一节处理；
  - `evidence-report`：evidence WAL 的数据质量报告（设计文档 16.4 第 3 步）：哈希链（含 `archive/` 里的段）、记录总数和按来源/类型的计数、时间范围、连接与每次断连的原因、盘口序号连续性（缺口数和位置）、快照次数、接收时钟是否单调、交易所时间戳减接收时间的分布、盘口/最优价/成交/标记价/参考价的最长静默和每秒消息数分位数、Fault 记录。单次运行时 `mm-report` 用 runlog 的启动时刻把它换算成绝对延迟的估计值（`latency_p50_ms_estimate`）。
- `--pack` 生成 `<out>.tar.gz`，**只有** `summary.md`、`summary.json`、`runlog/` 下的文件和 `alerts.jsonl`。**没有** WAL 原文、`archive/`、检查点和配置。需要原始数据时另行用 `rsync` 拷整个实例目录（很大，先看第 11 节）。
- 退出码：0；`--bin` 的工具报失败时为 2（汇总照样写出）。
- 普查数据另用 `tools/market-census/analyze.py` 离线出报告，或者打包 `/var/lib/mm/census/<交易所>/` 带回。

## 14. 升级

按 `examples/README.md` 的 **“升级与离线 WAL 工具”** 一节操作，这里不重写。要点只有一条：新二进制的状态结构版本（`STATE_VERSION`）变了时，必须先用旧二进制干净停机、把需要的归档段放回原位、用新二进制 `wal-checkpoint` 补写检查点并 `wal-verify`，再启动。版本没变时：

```sh
cd /path/to/mm && git pull && cargo build --locked --release -p exchange-connectors
sudo deploy/bin/mm-install.sh --no-build      # 替换 /opt/mm 下的文件，不碰数据和 /etc/mm
sudo systemctl daemon-reload
sudo systemctl restart mm-shadow@kraken-PF_XBTUSD   # 干净停机后用新二进制 --resume
```

mm-install 发现有正在运行的实例时会提醒：它们在重启前一直用旧二进制。

## 15. 故障对照表

| 现象 | 原因 | 处理 |
|---|---|---|
| 单元停在 failed，日志有 `compliance_halt.json exists`，退出码 3；实例目录里有 `compliance_halt.json` | 交易所对 REST 或 WebSocket 握手回了 451 或 403。程序写下这个文件，之后拒绝一切请求，不重试；包装脚本不再启动 | 看文件内容（状态码、时间、请求）。原因解决之前不要启动。确认可以继续后，用 `exchange-connectors --venue … --symbol … clear-compliance-halt --state-dir <实例目录> --sha256 <该文件的 sha256>` 把它归档，再 `systemctl reset-failed` 并启动 |
| runlog `ws_throttled`，断连原因含 418 或 429 | 交易所限速。429：按 `Retry-After`（没有时至少 60 秒，超过 1 小时不等）等待后重连；418（或 429 的 `Retry-After` 超过 1 小时）：worker 结束，服务以退出码 75 退出，单元停在 failed，不自动重启（公开只读模式下冷却不落盘，自动重启会在封禁期内再次连接）。配了 `execution` 时，冷却记在 core WAL，冷却结束前服务拒绝启动；没有 `Retry-After` 的冷却有上限（见 `examples/README.md`“限速冷却”），确认已解除后可以停服务，用 `clear-request-cooldown` 提前清除 | 同一出口 IP 上是否还有别的程序（普查采集也算）在用同一交易所；退出码 75 时等过封禁期（Binance 文档写的是 2 分钟到 3 天），再 `systemctl reset-failed` 并启动。封禁期内继续发请求会让封禁变长 |
| 执行模式：halt `external_algo_order` 或 `margin_call`（告警 `halt`），一直不清除 | Binance 私有流收到 `ALGO_UPDATE`/`STRATEGY_UPDATE`/`GRID_UPDATE`/`CONDITIONAL_ORDER_TRIGGER_REJECT`（账户里有本系统不下的条件单、策略单或网格单），或 `MARGIN_CALL`。对账不能证明它们已经解除，所以不会自动清除；锁存期间不新增风险，内核按退出计划撤单 | 在交易所侧查明并撤掉那些单（或确认保证金率已恢复），停服务，用 `exchange-connectors --venue … --symbol … clear-operator-halt --config <配置> --halt <名字> --confirm-halt <名字> --note "<查过什么>"` 离线清除，再 `--resume` 启动；首轮完整对账无 issue 之后才会报价。只接受这两个 halt，详见 `examples/README.md`“人工清除 `external_algo_order`”。未经实网验证 |
| 告警 `wal_budget`，`report.json` 里 `shed_records` 增长 | core WAL 原位字节到了软水位（锁存 `wal_budget`），再往后到保留区就停止记录公开行情 | 看 runlog 有没有 `core_checkpoint_failed`、`archive_prune_withheld`：检查点写不出就没有段能归档。检查 `core_wal_segment_bytes` 和检查点设置；必要时调大 `maximum_core_wal_bytes`（盘要够）。干净停机后修改配置再启动。`wal_budget` 是 halt，会锁存；影子模式不交易，实际影响是公开观测停止 |
| 告警 `clock_jump`，runlog `clock_jump`（带 `mono_gap_ms`、`wall_gap_ms`） | 单调钟和墙钟的推进相差超过 2 秒，或一轮超过 10 秒：主机或虚拟机被暂停、挂起，或 NTP 做了大的步进 | 积压被丢弃（计入 `shed_records`），盘口失效后自动重订阅，不需要手动处理。经常出现时查 `chronyc tracking`、虚拟机是否被暂停或超卖、`makestep` 设置 |
| 告警 `unclean_restart`，runlog `resume_after_unclean_stop` | 上次是崩溃、`kill -9`、OOM、或停机超时被 systemd 终止 | 看 `journalctl -u mm-shadow@<实例>` 里上次退出前的日志和 `dmesg`（OOM）。服务会继续运行，halt 保持锁存（影子模式不交易）。这段数据在 `evidence-report` 里会显示一次断开 |
| 启动失败：`journal torn tail … strict tail policy refuses to resume` | 上次写到一半被杀，WAL 最后一条记录不完整 | 在 `/etc/mm/<实例>.env` 里临时加 `TAIL_POLICY=repair-torn`，`systemctl reset-failed` 后启动一次：不完整的那条先复制到 `quarantine/`，再截掉。**启动成功后删掉这一行**。中间位置的损坏任何策略都拒绝，交统筹 |
| runlog `stream_worker_exhausted`，服务出错退出 | 连续不稳定连接超过 `reconnects`（示例 100）：每条连接就绪后不足 `reconnect_reset_after_ms`（默认 300000）就断开，各计 1 次；稳定够这个时长清零。主动轮换（runlog `connection_rotated`）和公开流过载重订阅不计数 | 失败安全：服务停止，systemd 重启后计数从头开始。出现说明连接反复建立又很快断开，看 runlog 里的断连原因 |
| 单元 failed，`Start request repeated too quickly` | 30 分钟内启动超过 5 次 | 先按日志找根因，再 `systemctl reset-failed mm-shadow@<实例>` |
| 启动失败，退出码 78 | 配置缺失，或不是公开只读配置，或与 `/etc/mm/<实例>.env` 不一致，或路径不在实例目录 | 按日志里的原因用 mm-mkconfig 重新生成；不要手改成非公开配置 |
| `mm-census@binance` failed，退出码 3 | 普查采集收到 HTTP 451 | 不会自动重启。原因解决之前不要启动 |
| `wal-verify` 报 `incompatible` 且 `resumable: false` | 检查点是旧状态版本写的，而需要的段已经归档 | 按 `examples/README.md` 的升级一节：段移回原位，`wal-checkpoint`，再 `wal-verify` |

## 16. 本目录里的东西

| 文件 | 作用 |
|---|---|
| `bin/mm-install.sh` | 构建并安装；`--dry-run` 只打印 |
| `bin/mm-preflight.sh` | 上线前自检 |
| `bin/mm-mkconfig.py` | 从合约规则生成公开影子配置 |
| `bin/mm-shadow-run`、`bin/mm-shadow-stop` | 单元的启动/停止包装 |
| `bin/mm-report.py` | 汇总与打包 |
| `systemd/mm-shadow@.service`、`systemd/mm-census@.service` | 单元文件 |
| `tests/` | 离线测试，运行：`python3 -m unittest discover -s deploy/tests -v`（在仓库根目录）；fixture 来源见 `tests/fixtures/README.md` |

已验证到什么程度：脚本和工具都有离线测试；`evidence-report`、`mm-report` 在 2026-11-11 的 Kraken 实录 WAL 上实际跑过。systemd 单元和整套流程**没有在一台真实 Linux 服务器上跑过**，第一次部署时请逐步核对上面每一步的输出。

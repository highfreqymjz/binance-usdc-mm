# Binance 公开只读采集部署

这里部署 Binance 公开行情 Recorder；不交付私有账户、真实订单权限或实盘 watchdog。独立 `exchange-connectors shadow` 是 no-send QVI 入口，必须显式提供完整有效的 ModelRelease。`mm-decision-shadow@` 提供该入口的独立 systemd 部署包装；它不生成或校准模型，也不把 Recorder 冒充 Decision Shadow。标准完整联合模型发布包和目标主机验收仍未完成。

`mm-shadow-run` 要求 `private=false`，没有 execution、control_socket 或任何模型发布配置，交易能力关闭；它只是 Recorder。`mm-decision-shadow-run` 则要求 `private=false`、无 execution/control socket、所有交易能力关闭，并要求 hash 绑定的 `model_release_file` 位于该实例目录；启动器与 `shadow` 进程分别校验安全边界，服务端再校验 release 内容及完整性。release 缺失、哈希不符或模型结构不完整时启动失败。Recorder 与 Decision Shadow 应使用不同实例目录和 WAL。合约规则示例必须根据 Binance 实际 exchangeInfo 生成；不能直接启用账户或交易。

## 安装

需要 Linux、systemd、Rust（MSRV 1.94）、C 工具链、Python 3.9+ 和 chrony。普通用户构建，独立服务用户运行；安装脚本不会启动服务，也不覆盖已有账户配置或数据。

```sh
cargo build --locked --release -p exchange-connectors --no-default-features
cargo build --locked --release -p exchange-connectors --no-default-features --features offline-tools --bin exchange-offline
cargo build --locked --release -p mm-sim --bin account-economics
sudo useradd --system --home-dir /var/lib/mm --shell /usr/sbin/nologin mm
sudo deploy/bin/mm-install.sh --no-build
sudo systemctl daemon-reload
```

安装器默认只构建和安装不含签名下单传输的 `exchange-connectors`，并提供 `--dry-run`、`--prefix`、`--unit-dir`、`--config-dir`、`--state-root`、`--user`、`--target-dir`。`--with-live-orders` 是显式 opt-in，会构建含签名订单传输的二进制；它不能用于 Recorder/Decision Shadow 实例。安装器还安装离线运维 `exchange-offline`、包装脚本、Binance 示例、公开数据工具与 systemd 模板，并记录提交与二进制 hash。

## 首次 Binance 公开连接

先完成 [Binance 首次连接清单](../examples/BINANCE_FIRST_CONNECT_CHECKLIST.md) 的公开只读部分，记录实际结果。

BTCUSDC 仅作路径示例；单交易对最终选择及规则必须明确记录。

```sh
sudo -u mm mkdir -m 0750 /var/lib/mm/binance-BTCUSDC
sudo -u mm /opt/mm/bin/exchange-connectors --venue binance --environment live --symbol BTCUSDC \
  query instruments --state-dir /var/lib/mm/binance-BTCUSDC > /tmp/binance-instruments.json
sudo -u mm /opt/mm/bin/mm-mkconfig.py --venue binance --symbol BTCUSDC \
  --instruments /tmp/binance-instruments.json \
  --example /opt/mm/share/examples/binance-shadow.json --out /var/lib/mm/binance-BTCUSDC
```

`mm-mkconfig` 从原生合约规则精确生成 tick/lot/乘数/数量和预算维度；拒绝非 USDC 永续、错误状态或不能精确表示的规则。保留输入规则文件的 hash。已有配置默认拒绝覆盖；规则变更后不得强行沿用身份不一致的 WAL。

在 `/etc/mm/binance-BTCUSDC.env` 设置 `VENUE=binance`、`SYMBOL=BTCUSDC`、`ENVIRONMENT=live`。确认规则、时钟、空间、留存和首次连接证据后，才可由操作者启用 `mm-shadow@binance-BTCUSDC`。

## 启动 Core Decision Shadow

Decision Shadow 需要经过真实数据校准、`build-release` / `verify-release` 校验并审查的完整联合 `ModelRelease`。仓库当前没有可作为生产模型的标准完整 release；在此发布链完成前，下面的服务会因缺少/不合格模型拒绝启动。不得使用合成 fixture、模拟或回测输出替代这项前置条件。

准备独立实例，例如 `/var/lib/mm/binance-BTCUSDC-decision`，并为其单独创建 `/etc/mm/binance-BTCUSDC-decision.env`。以公开 Recorder 配置为基础生成该实例的 config，确认 WAL/stop 路径全部指向此新目录，并在 `model_release_file` 中填写该目录内 release 的绝对路径、文件 SHA-256 和字节上限；删除 `model_release`、`execution`、`control_socket`，保持 `private=false` 与所有交易能力关闭。先对 release 执行 `exchange-offline verify-release`，再启动独立 unit：

```sh
sudo systemctl enable --now mm-decision-shadow@binance-BTCUSDC-decision
```

Decision Shadow 仅将真实公开事件送入 `mm-core`，记录 no-send QVI Proposal；它不创建订单生命周期，也不授权真实发送。持续运行、日志延迟/完整性及目标主机资源仍须单独验收。两种服务不能共用 WAL 或运行目录。

## 运维工具

默认 `exchange-connectors` 是无签名下单传输的公开 Recorder/Decision Shadow 与只读查询入口。只有显式使用 `--features live-orders` 构建才包含真实发送路径。证据报告、WAL 检查/基准及发布制品校验由独立 `exchange-offline` 提供；录制观察导出与离线校准由 `mm-sim-replay` 提供，按需构建运行，不由部署包安装；它不包含假设撮合或完整订单生命周期 Replay，也不是在线 QVI Decision Shadow。只读账户经济评价工具 `account-economics` 归 `mm-sim` 包构建，由安装器作为离线运维工具安装。手动运行连接器离线命令时使用 `--venue binance --symbol <symbol>` 前缀。

- `mm-preflight.sh`：操作者按需执行的主机/构建/离线 smoke/WAL 吞吐检查。
- `mm-shadow-stop`：写停止标记并等待公开服务结束；不证明真实账户已撤单或清仓。
- `mm-report.py`：整理运行状态与证据报告；不把合成或公开成交当账户收益。
- `mm-census`：Binance 公开 REST 普查采集；`/etc/mm/census.env` 只配置 `CENSUS_HOURS` 和逗号分隔的 `CENSUS_SYMBOLS`，模型研究工具按需离线运行。

## 升级与数据

部署包内的首次连接清单和配置说明在 `share/examples/`，运行手册、实施状态和最终设计在 `share/docs/`。

先停止对应实例、保留原始配置与 WAL、记录旧新版本和 hash，再按 [运行手册](../docs/OPERATIONS.md) 处理状态版本和恢复。日志保留、轮换及空间预算必须按目标主机测量。不得清空 WAL 来绕过恢复失败。

私有对账、实际费率、主服务与独立 watchdog 的配置/安装/接管/退出/回滚是尚待完成的交付，见 [实施状态](../docs/IMPLEMENTATION_STATUS.md)。

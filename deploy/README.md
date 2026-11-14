# Binance 公开只读采集部署

这里部署 Binance 公开行情 Recorder；不交付私有账户、真实订单权限或实盘 watchdog。独立 `exchange-connectors shadow` 是单独的 no-send QVI 入口，必须显式提供完整有效的 ModelRelease。标准完整联合模型发布包和目标主机验收仍未完成。

`mm-shadow-run` 要求 `private=false`，没有 execution、control_socket 或任何模型发布配置，交易能力关闭；它只是 Recorder。`shadow` 命令由 Core 独立检查 `model_release_file` 的 SHA-256 和大小上限，并且拒绝缺少完整 ModelRelease 的启动。合成示例必须根据 Binance 实际 exchangeInfo 生成规则；不能直接启用账户或交易。

## 安装

需要 Linux、systemd、Rust（MSRV 1.94）、C 工具链、Python 3.9+ 和 chrony。普通用户构建，独立服务用户运行；安装脚本不会启动服务，也不覆盖已有账户配置或数据。

```sh
cargo build --locked --release -p exchange-connectors
cargo build --locked --release -p exchange-connectors --no-default-features --features offline-tools --bin exchange-offline
cargo build --locked --release -p mm-sim --bin account-economics
sudo useradd --system --home-dir /var/lib/mm --shell /usr/sbin/nologin mm
sudo deploy/bin/mm-install.sh --no-build
sudo systemctl daemon-reload
```

安装器提供 `--dry-run`、`--prefix`、`--unit-dir`、`--config-dir`、`--state-root`、`--user`、`--target-dir`。安装 live `exchange-connectors` 与离线运维 `exchange-offline` 二进制、包装脚本、Binance 示例、公开数据工具与 systemd 模板，并记录提交与二进制 hash。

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

## 运维工具

`exchange-connectors` 是 live 服务和只读查询入口。证据报告、WAL 检查/基准及发布制品校验由独立 `exchange-offline` 提供；该二进制以 `--no-default-features` 构建，不包含订单发送入口。录制观察导出与离线校准由 `mm-sim-replay` 提供，按需构建运行，不由部署包安装；它不包含假设撮合或完整订单生命周期 Replay，也不是在线 QVI Decision Shadow。只读账户经济评价工具 `account-economics` 归 `mm-sim` 包构建，由安装器作为离线运维工具安装。手动运行连接器离线命令时使用 `--venue binance --symbol <symbol>` 前缀。systemd 服务始终指向 live 二进制。

- `mm-preflight.sh`：操作者按需执行的主机/构建/离线 smoke/WAL 吞吐检查。
- `mm-shadow-stop`：写停止标记并等待公开服务结束；不证明真实账户已撤单或清仓。
- `mm-report.py`：整理运行状态与证据报告；不把合成或公开成交当账户收益。
- `mm-census`：Binance 公开 REST 普查采集；`/etc/mm/census.env` 只配置 `CENSUS_HOURS` 和逗号分隔的 `CENSUS_SYMBOLS`，模型研究工具按需离线运行。

## 升级与数据

部署包内的首次连接清单和配置说明在 `share/examples/`，运行手册、实施状态和最终设计在 `share/docs/`。

先停止对应实例、保留原始配置与 WAL、记录旧新版本和 hash，再按 [运行手册](../docs/OPERATIONS.md) 处理状态版本和恢复。日志保留、轮换及空间预算必须按目标主机测量。不得清空 WAL 来绕过恢复失败。

私有对账、实际费率、主服务与独立 watchdog 的配置/安装/接管/退出/回滚是尚待完成的交付，见 [实施状态](../docs/IMPLEMENTATION_STATUS.md)。

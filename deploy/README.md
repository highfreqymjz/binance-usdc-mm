# Binance 公开只读采集部署

这里只交付 Binance 公开行情 shadow/census，不交付私有账户、模型报价或实盘 watchdog。

`mm-shadow-run` 只接受两种公开只读配置，都要求 `private=false`、没有 execution/control_socket，交易能力关闭：

- **录制影子**（默认）：没有 `model_release`/`model_release_file`，只收行情、写 WAL，不算决策。
- **模型决策影子**（`"decision_shadow": true`）：装一个模型发布包（`model_release_file`，放在实例目录里，按 sha256 校验），收同样的公开行情，按发布包的复核时间算出提议，写进 runlog 的 `shadow_proposal`（选择、价值、相对不新增风险基线的优势、复核时间、计算耗时）。提议在发布包拷贝上计算，内核不准备任何命令；配置校验拒绝 `decision_shadow` 与私有流、execution、control_socket 同时出现。影子始终从空仓无挂单的状态决策，不模拟提议之后的成交。端到端证据：`driver_e2e_tests::e2e_decision_shadow_proposes_and_never_writes_unverified_live`（本地替身、合成发布包，未经实网验证）。

合成示例必须根据 Binance 实际 exchangeInfo 生成规则；不能直接启用账户或交易。

## 安装

需要 Linux、systemd、Rust（MSRV 1.94）、C 工具链、Python 3.9+ 和 chrony。普通用户构建，独立服务用户运行；安装脚本不会启动服务，也不覆盖已有账户配置或数据。

```sh
cargo build --locked --release -p exchange-connectors
sudo useradd --system --home-dir /var/lib/mm --shell /usr/sbin/nologin mm
sudo deploy/bin/mm-install.sh --no-build
sudo systemctl daemon-reload
```

安装器提供 `--dry-run`、`--prefix`、`--unit-dir`、`--config-dir`、`--state-root`、`--user`、`--target-dir`。安装二进制、包装脚本、Binance 示例、公开数据工具与 systemd 模板，并记录提交与二进制 hash。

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

- `mm-preflight.sh`：操作者按需执行的主机/构建/离线 smoke/WAL 吞吐检查。磁盘项按 `--config FILE`（每个实例的 `config.json` 各给一次）计算每实例需求：`maximum_core_wal_bytes` + `maximum_evidence_wal_bytes` + 2 × `archive_retention.maximum_bytes` + `runlog.maximum_total_bytes`，向上取整到 GiB，缺任一上限即失败；不给 `--config` 时按实例数 × `--gb-per-instance`（默认 70 GiB）。另加 `--census-gb`（普查本地保留）。东京服务器（58 GB 盘，约 51 GB 空闲）按每实例约 21 GiB、普查保留一天约 17 GiB 规划；Binance WAL 每帧字节数尚未实测，该数字是估计。
- `mm-shadow-stop`：写停止标记并等待公开服务结束；不证明真实账户已撤单或清仓。
- `mm-report.py`：整理运行状态与证据报告；不把合成或公开成交当账户收益。
- `mm-census@binance`：公开 REST 采集；模型研究工具按需离线运行。

## 升级与数据

部署包内的首次连接清单和配置说明在 `share/examples/`，运行手册、实施状态和最终设计在 `share/docs/`。

先停止对应实例、保留原始配置与 WAL、记录旧新版本和 hash，再按 [运行手册](../docs/OPERATIONS.md) 处理状态版本和恢复。日志保留、轮换及空间预算必须按目标主机测量。不得清空 WAL 来绕过恢复失败。

私有对账、实际费率、主服务与独立 watchdog 的配置/安装/接管/退出/回滚是尚待完成的交付，见 [实施状态](../docs/IMPLEMENTATION_STATUS.md)。

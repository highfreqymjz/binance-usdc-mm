# Binance Shadow Run 部署

这里部署 Shadow Run：Binance 公开行情、硬性不发送订单。不交付私有账户、真实订单权限或实盘 watchdog（Real Run 需另行授权，见[运行手册](../docs/OPERATIONS.md)）。

一个实例只有一个启动器 `mm-shadow-run`、一个 unit `mm-shadow@.service`、一份 `config.json`：

- 没有 `model_release_file`：只读采集真实公开行情（evidence WAL + core WAL + runlog），runlog 和退出报告的 `model` 字段写明 `ModelUnavailable: no ModelRelease configured`，不产生任何候选或替代模型。
- 有 `model_release_file`（实例目录内的绝对路径 + SHA-256 + 字节上限）：同一 Core 加载冻结 Release，runlog 记录 no-send QVI 候选（`Model/DecisionShadowEvaluated`，`send_authorized=false`）；Release 不完整或哈希不符时拒绝启动。

启动器与 `shadow` 进程分别检查：`private=false`、无 execution、无 control_socket、无内联 `model_release`、所有交易能力为 false、配置身份与环境一致、WAL/stop 路径在实例目录内、必须配置 runlog。合约规则必须由 Binance 实际 exchangeInfo 生成。

## 构建与安装

在兼容的 Linux x86_64 环境（或 macOS 上 `cargo zigbuild --target x86_64-unknown-linux-gnu`）构建，不在服务器上编译：

```sh
cargo build --locked --release -p exchange-connectors
cargo build --locked --release -p exchange-connectors --no-default-features --features offline-tools --bin exchange-offline
```

服务器需要 systemd、Python 3.9+ 和 chrony。上传二进制后：

```sh
sudo useradd --system --home-dir /var/lib/mm --shell /usr/sbin/nologin mm
sudo deploy/bin/mm-install.sh --no-build --target-dir <DIR，二进制在 DIR/release/ 下>
sudo systemctl daemon-reload
```

安装器提供 `--dry-run`、`--prefix`、`--unit-dir`、`--config-dir`、`--state-root`、`--user`、`--target-dir`；安装 `exchange-connectors`、`exchange-offline`、脚本、Binance 示例和 `mm-shadow@.service`，记录提交与二进制 hash。不启动服务，不覆盖已有配置或数据。

## 生成配置并启动

BTCUSDC 仅作路径示例。

```sh
sudo -u mm mkdir -m 0750 /var/lib/mm/binance-BTCUSDC
sudo -u mm /opt/mm/bin/exchange-connectors --venue binance --environment live --symbol BTCUSDC \
  query instruments --state-dir /var/lib/mm/binance-BTCUSDC > /tmp/binance-instruments.json
sudo -u mm /opt/mm/bin/mm-mkconfig.py --venue binance --symbol BTCUSDC \
  --instruments /tmp/binance-instruments.json \
  --example /opt/mm/share/examples/binance-shadow.json --out /var/lib/mm/binance-BTCUSDC
sudo cp /etc/mm/shadow.env.example /etc/mm/binance-BTCUSDC.env   # VENUE / SYMBOL / ENVIRONMENT
sudo systemctl enable --now mm-shadow@binance-BTCUSDC
```

`mm-mkconfig` 从原生合约规则精确生成 tick/lot/乘数/数量和预算维度，拒绝非 USDC 永续、非交易状态或不能精确表示的规则，并保留规则文件 hash。已有配置默认拒绝覆盖。

手续费：默认 `fee_schedule=null`。带模型成交的 Release 需要合约里的费率表，且 Release 的合约 hash 必须与服务合约一致；此时用 `--maker-fee-millibp N --taker-fee-millibp N` 写入一份标明"运维声明的 Shadow 假设，不是账户费率"的费率表。Real Run 必须改用账户 `GET /fapi/v1/commissionRate`。

加入模型：用 `exchange-offline export-training` → `calibrate-release` → `build-release` → `verify-release` 得到 release，放进实例目录，在 `config.json` 写入 `model_release_file {path, sha256, maximum_bytes}`，重启 unit。改了合约或配置身份后不得续用旧 WAL。

## 运维工具

- `exchange-offline`：`evidence-report`、`wal-verify`、`wal-checkpoint`、`wal-bench`、`export-training`、`calibrate-release`、`build-release`、`verify-release`。以 `--no-default-features` 构建，不含订单发送入口；手动运行时加 `--venue binance --symbol <symbol>` 前缀。
- `mm-preflight.sh`：时钟、磁盘（`--gb-per-instance` 按目标主机实测设置）、文件句柄、Python、两个二进制能否启动、WAL 吞吐。
- `mm-shadow-stop`：写停止标记并等待服务退出。
- `mm-report.py`：整理运行状态与证据报告；不把公开成交当账户收益。

## 升级与数据

先停止实例、保留原始配置与 WAL、记录新旧版本和 hash，再按[运行手册](../docs/OPERATIONS.md)处理状态版本和恢复。不得清空 WAL 来绕过恢复失败。

# Binance 生产部署：目标架构与当前安装器的差距

本页按照[最终设计 §15–17](../docs/FINAL_SYSTEM_DESIGN.md)规定部署目标。**当前 `deploy/` 只安装一套 Shadow（单 launcher / 单 unit），还不是已验收的 Real 生产安装器**；实际代码缺口见[实施状态](../docs/IMPLEMENTATION_STATUS.md)，权限和操作见[运行手册](../docs/OPERATIONS.md)。

## 最终部署合同

- **Linux Release Build**：本地开发；在与目标服务器 CPU/ABI 一致的 Linux 构建环境使用锁定 Rust toolchain / Cargo.lock / Release profile 产生不可变二进制。不能把 macOS 可执行文件直接上传到 Linux；也不能在繁忙 Real 服务器上边编译边交易。
- **双 crate、双运行模式**：最终只安装 `mm-core` 嵌入的 `exchange-connectors` 主二进制。**一套 Shadow unit / launcher**：真实公共数据、完整模型时的 no-send QVI，否则只读 `ModelUnavailable`。**一套经授权 Real unit / launcher**：相同 Core，真实私有账户和发送能力。独立 fenced watchdog 只负责撤单/核账/必要减险，不是第三策略。
- **不可变 Release**：二进制 SHA、代码提交、配置 schema、不可变模型语义/后验表示/认证域与净财富继续价值一致的 SHA、绝对授权 T/处置 g、方向/持有时限及风险/学习委托、Binance 最新规则/费率身份与权限共同构成发布 manifest；交易所事实必须在启动时重新从 API 获取，不因 manifest 就认定永久有效。
- **部署目录**：`/opt/mm/releases/<sha>/`、`/opt/mm/current`、`/etc/mm/`、`/var/lib/mm/model/`、`/var/lib/mm/state/`、`/var/lib/mm/logs/{rolling,incidents,reports}`；凭据最小权限，不入 Git 或日志。
- **保护**：Real 首单前启用 Binance 交易所 `countdownCancelAll`，独立 watchdog 已可接管/Cancel All/查询；停止后必须核验普通及适用条件/Algo 订单和真实仓位。`Clean` 只有真实核账才可声明，无法联系交易所则保留 `Unclean`。
- **日志**：正常完整 Debug 默认 60 秒（可 30–60 秒）有界循环；关键交易 WAL 与异常前后证据独立留存。分段记录 Receive→Proposal→Send/ACK、因果和交易所时间，真实 P99.9 目标不是当前实测。
- **升级**：先 Freeze 新风险→撤单/核账→核验剩余仓位/UNKNOWN、旧新模型后验迁移、继续价值和 WAL 兼容、实际已消耗 r→上传不可变版本→目标机 Shadow→单独人工授权 Real。模型回退与软件回滚不会撤销真实订单/账户变动或恢复已消耗预算。
- **正常后验状态变化不发布**：同一 M 合同下真实 Fill/未成交/新消息只更新 b 并评价已认证域内 V^M；模型语义/适用域/终点/风险合同改变时才需要新相容价值版本。
- **绝对终点**：到用户声明 T 时停止正常 Maker 新风险，执行 g 撤单/核账/处置；T 后可能仍有未决确认、费用或退出失败，继续真实账务与保护而非立即宣告 Clean。
- **不运行 CI/模拟场**：Linux 服务器上的真实 Shadow 和必要安全/性能检查按风险人工执行；没有 GitHub Actions、策略 Replay、虚拟订单或盈利回测。

## 当前安装器实际行为（不是最终验收）

`deploy/bin/mm-install.sh --no-build --target-dir DIR`（二进制在 `DIR/release/`）安装：

- `exchange-connectors`（live）与 `exchange-offline`（`--no-default-features --features offline-tools`，不含发送入口）；
- 唯一 `mm-shadow-run` + `mm-shadow@.service`：运行 `shadow`。没有 `model_release_file` 时只读采集并在 runlog / 退出报告写 `ModelUnavailable`；有 SHA 绑定的 Release 时记录 no-send QVI 候选。启动器拒绝 private、execution、control_socket、内联 `model_release`、非 false 的交易能力、缺 runlog；
- `mm-mkconfig.py`、`mm-preflight.sh`、`mm-report.py`、`mm-shadow-stop`。

不再安装 `mm-sim`/`account-economics`、第二套 Shadow 或 `RUNTIME_BOUNDARIES.md`。**当前没有经核验的完整联合 Release，也没有已经完整交付的 Real + watchdog 安装/接管链**；安装成功不等于完整 QVI Shadow，更不能开启真实资金。

### 当前 Shadow 安装步骤

在 macOS 用 `cargo zigbuild --locked --release --target x86_64-unknown-linux-gnu -p exchange-connectors`（及 `--no-default-features --features offline-tools --bin exchange-offline`）或在兼容 Linux 构建环境产出二进制，上传到服务器后：

```sh
sudo useradd --system --home-dir /var/lib/mm --shell /usr/sbin/nologin mm
sudo deploy/bin/mm-install.sh --no-build --target-dir <DIR>
sudo systemctl daemon-reload
sudo deploy/bin/mm-preflight.sh --bin /opt/mm/bin/exchange-connectors --offline-bin /opt/mm/bin/exchange-offline --gb-per-instance 30
sudo -u mm mkdir -m 0750 /var/lib/mm/binance-SOLUSDC
sudo -u mm /opt/mm/bin/exchange-connectors --venue binance --environment live --symbol SOLUSDC \
  query instruments --state-dir /var/lib/mm/binance-SOLUSDC > /tmp/instruments.json
sudo -u mm /opt/mm/bin/mm-mkconfig.py --venue binance --symbol SOLUSDC --instruments /tmp/instruments.json \
  --example /opt/mm/share/examples/binance-shadow.json --out /var/lib/mm/binance-SOLUSDC
printf 'VENUE=binance\nSYMBOL=SOLUSDC\nENVIRONMENT=live\n' | sudo tee /etc/mm/binance-SOLUSDC.env
sudo systemctl enable --now mm-shadow@binance-SOLUSDC
```

交易对是示例。必须在账户/区域允许访问 Binance 的主机运行；451/403 是阻断，不得改域名绕过。合约/额度以真实 `exchangeInfo` 为准。手续费：默认 `fee_schedule=null`；带模型成交的 Release 需要同一合约费率表时，用 `mm-mkconfig.py --maker-fee-millibp N --taker-fee-millibp N` 写入，费率表 `source` 标明"运维声明的 Shadow 假设，不是账户费率"；Real 必须改用账户 `commissionRate`。

加入模型：`exchange-offline export-training` → `calibrate-release` → `build-release` → `verify-release --dataset … --plan …`（重算校准并重建核对），release 放进实例目录，`config.json` 写 `model_release_file {path, sha256, maximum_bytes}`，重启 unit。首次连接和账户只读核验见[首次连接清单](../examples/BINANCE_FIRST_CONNECT_CHECKLIST.md)。

## 最终部署交付完成条件

`mm-install.sh` 或其唯一替代物（已不再安装 `mm-sim`、第二套 Shadow 和 `RUNTIME_BOUNDARIES`）还需要：能安装不可变二进制、单 Shadow、受权 Real 与受限 watchdog，能安全停止/恢复/回滚，能输出实际延迟、资金和事故状态。**直到代码和目标服务器都满足，部署状态仍是 NotVerified。**

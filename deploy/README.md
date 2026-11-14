# Binance 影子与只读部署

这里交付 Binance 公开行情 shadow/census，以及一个没有下单能力的私有只读实例（见“私有只读”）；不交付模型报价或实盘 watchdog。

`mm-shadow-run` 按单元给的 `MM_KIND` 校验配置：`mm-shadow@`（默认 `shadow`）只接受下面两种公开只读配置，都要求 `private=false`、没有 execution/control_socket，交易能力关闭；`mm-readonly@`（`readonly`）只接受私有只读配置（见“私有只读”）：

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

## 私有只读（设计 16.4 第 5 步准备）

真实账户的私有流与只读核验，**没有任何下单能力**：配置 `"private": true, "read_only": true`，没有 `execution`、`control_socket`、`decision_shadow`、模型包；服务校验拒绝任何违反（`account_check::tests::the_private_read_only_example_validates_and_refuses_order_capability`）。示例 `examples/binance-private-readonly.json`。单元 `mm-readonly@.service`（`MM_KIND=readonly`，只有它读取 API 密钥文件；`mm-shadow@` 拒绝私有配置）。没有对账读，内核会一直停在 `reconciliation_required`，这是只观察的预期状态。

**负责人操作（密钥只由负责人处理，不交给任何 agent，不进仓库、不发消息）：**

1. 在币安主账户下建一个子账户，开通 USDⓈ-M 合约。只读阶段不需要转入资金。
2. 在子账户的合约设置里：持仓模式选单向（One-way）；关闭联合保证金（Multi-Assets，即单币种保证金）；SOLUSDC 设为逐仓（Isolated）；关闭自动追加保证金。maker 手续费必须恰为 0（`account-check` 核验，非 0 不新增风险）。
3. 在子账户的 API 管理里建一个系统生成（HMAC）的密钥：只勾选“允许读取”（Enable Reading），不勾选现货/杠杆交易、合约交易、提现、万向划转等任何其他权限；“IP 访问限制”选“仅限受信任 IP”，填东京服务器的公网 IP。
4. 在东京服务器上写入密钥文件（不要放进 shell 历史）：

   ```sh
   sudo install -m 0600 -o root -g root /dev/null /etc/mm/binance-SOLUSDC-private.env
   sudoedit /etc/mm/binance-SOLUSDC-private.env
   # 内容：
   # VENUE=binance
   # SYMBOL=SOLUSDC
   # ENVIRONMENT=live
   # BINANCE_API_KEY=...
   # BINANCE_API_SECRET=...
   ```

   文件属主 root、权限 0600；systemd 在降到 `mm` 用户之前读取。
5. 可选：在实例配置的 `account_check.key` 里写下你的核实记录：`{"withdrawals_disabled": true, "ip_restricted_to": ["<东京服务器公网 IP>"], "checked": "<日期 你的名字>"}`。它只写进核验结果的说明里，不作为合格依据；密钥权限由 `account-check` 从币安读取。

**我们这边的命令：**

```sh
# 配置（规则从 exchangeInfo 生成）
sudo -u mm mkdir -m 0750 /var/lib/mm/binance-SOLUSDC-private
sudo -u mm /opt/mm/bin/exchange-connectors --venue binance --environment live --symbol SOLUSDC \
  query instruments --state-dir /var/lib/mm/binance-SOLUSDC-private > /tmp/binance-instruments.json
sudo -u mm /opt/mm/bin/mm-mkconfig.py --venue binance --symbol SOLUSDC --instruments /tmp/binance-instruments.json \
  --example /opt/mm/share/examples/binance-private-readonly.json --out /var/lib/mm/binance-SOLUSDC-private
# 启动前账户核验：只读，五个读请求，退出码 0 才算合格；结果另写进实例 runlog
sudo systemd-run --quiet --pipe --wait --uid=mm --gid=mm \
  --property=EnvironmentFile=/etc/mm/binance-SOLUSDC-private.env \
  /opt/mm/bin/exchange-connectors --venue binance --environment live --symbol SOLUSDC \
  account-check --config /var/lib/mm/binance-SOLUSDC-private/config.json
# 启动、检查、停止
sudo systemctl start mm-readonly@binance-SOLUSDC-private
systemctl status mm-readonly@binance-SOLUSDC-private
grep '"account_check_' /var/lib/mm/binance-SOLUSDC-private/runlog/runlog-*.ndjson
sudo systemctl stop mm-readonly@binance-SOLUSDC-private
```

`account-check` 的每一项（`account_check_item`，`detail` 为 `<项> <pass|fail|unknown> <来源>: <说明>`，`hash` 为证据 sha256），最后一条 `account_check_summary`（`eligible`、`failed`、`unknown`）：

| 项 | 读取 | 合格条件 | 读不到 |
|---|---|---|---|
| `product` | `GET /fapi/v1/exchangeInfo` | `contractType=PERPETUAL`、`status=TRADING`、`marginAsset=quoteAsset=USDC` | unknown |
| `maker_fee_zero` | `GET /fapi/v1/commissionRate?symbol=` | `makerCommissionRate` 恰为 0（负费率也不算） | unknown |
| `one_way` | `GET /fapi/v1/accountConfig` | `dualSidePosition=false` | unknown |
| `single_asset` | 同上 | `multiAssetsMargin=false` | unknown |
| `isolated` | `GET /fapi/v1/symbolConfig?symbol=` | `marginType=ISOLATED` | unknown |
| `auto_add_margin_off` | 同上 | `isAutoAddMargin` 为 false（布尔或文档示例中的字符串 `"false"`） | unknown |
| `api_key_no_withdrawal` | `GET /sapi/v1/account/apiRestrictions`（`api.binance.com`，签名） | `enableWithdrawals=false`、`enableInternalTransfer=false`、`enableReading=true`、`ipRestrict=true`；`enableFutures` 只读部署为 false、交易部署为 true；说明里逐项写 `字段=值 ok/bad/missing` | unknown（接口不可达或返回错误；负责人记录不能替代） |

出站白名单：Binance 只放行 `fapi.binance.com` 的 `/fapi/` 路径，加上实盘环境下对 `api.binance.com` 的这一个签名 `GET /sapi/v1/account/apiRestrictions`；其他任何 SAPI/现货路径、方法或 demo 环境在解析域名之前就被拒绝（`rest::egress_tests::the_egress_allowlist_admits_only_the_api_restrictions_read`）。

任何一项 fail 或 unknown，账户不合格：只读运行照常，但以后的交易部署不得新增风险。撤销：负责人在币安删除该密钥，并在服务器上 `sudo shred -u /etc/mm/binance-SOLUSDC-private.env`。

## 运维工具

- `mm-preflight.sh`：操作者按需执行的主机/构建/离线 smoke/WAL 吞吐检查。磁盘项按 `--config FILE`（每个实例的 `config.json` 各给一次）计算每实例需求：`maximum_core_wal_bytes` + `maximum_evidence_wal_bytes` + 2 × `archive_retention.maximum_bytes` + `runlog.maximum_total_bytes`，向上取整到 GiB，缺任一上限即失败；不给 `--config` 时按实例数 × `--gb-per-instance`（默认 70 GiB）。另加 `--census-gb`（普查本地保留）。东京服务器（58 GB 盘，约 51 GB 空闲）按每实例约 21 GiB、普查保留一天约 17 GiB 规划。实测：东京影子（单交易对公开行情加决策影子）WAL 增长约 0.75 GB/h，按此每实例 21 GiB 约够 30 小时原位保留，需配 `archive_retention`/压缩。
- `mm-shadow-stop`：写停止标记并等待公开服务结束；不证明真实账户已撤单或清仓。
- `mm-report.py`：整理运行状态与证据报告；不把合成或公开成交当账户收益。
- `mm-census@binance`：公开 REST 采集；模型研究工具按需离线运行。

## 升级与数据

部署包内的首次连接清单和配置说明在 `share/examples/`，运行手册、实施状态和最终设计在 `share/docs/`。

先停止对应实例、保留原始配置与 WAL、记录旧新版本和 hash，再按 [运行手册](../docs/OPERATIONS.md) 处理状态版本和恢复。日志保留、轮换及空间预算必须按目标主机测量。不得清空 WAL 来绕过恢复失败。

私有对账、主服务与独立 watchdog 的配置/安装/接管/退出/回滚是尚待完成的交付；私有只读和 `account-check` 已交付但未在真实账户上运行。见 [实施状态](../docs/IMPLEMENTATION_STATUS.md)。

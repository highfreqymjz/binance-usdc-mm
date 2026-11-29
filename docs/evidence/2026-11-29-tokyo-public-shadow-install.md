# 2026-11-29 东京公共 Shadow：首次模型安装

范围：无账户、无密钥、无发送的公共 Shadow。本页只登记实测事实，不是盈利或真实执行结论。

## 运行身份

| 项 | 值 |
|---|---|
| 主机 | 东京 Lightsail，2 vCPU，约 1.9 GiB |
| 源码 | `5eb7e5e792a12d095cdea694312dfb17e9d659af`（main `1284e115` 加 PR #355） |
| 发布 | `c7662fd23af70d2638dea50fd795f805f3045c0cf27a0226aba553c1727dd4a9` |
| 实例 | `binance-BTCUSDC-shadow-c7662fd23af7`，首装时刻 2026-11-29 07:52 UTC，评价终点为首装后 24 小时 |
| 配置 | `mm-mkconfig.py --policy` 首装；策略取自上一实例 `binance-BTCUSDC-shadow-3cdf127707a5` 的运行与 Core 预算，授权字段全部为空 |

## 修复前（发布 `e5432ba1`，实例 `…-3cdf127707a5`）

- 07:22–07:42 UTC，Learner 持续发布模型，`model_lifecycle.json` 的 `installs` 为 0，拒绝原因为 `market installation awaits evidence at the current Core cut`。
- 同一时刻 `core-committed.json` 序号 586206，发布绑定的切面 585058。
- 同一时刻 `status.json` 的状态序号 1761209，日志记录序号 662226。

## 修复后

- 07:52:35 启动，约 08:03 盘口有效且 5 路公共流齐全。
- 08:05 首次 `InstallModel` 成功（model epoch 1），之后随 Learner 更新在同一记忆基底上 `SwitchModel`，`retired_epochs` 0，`model_fault`、`model_unavailable`、`market_degraded` 均为空。
- `mm-check-shadow.py --seconds 60`（08:07:12 UTC 起）：结果 `observed_progress`，阶段 `MODEL_READY`。

| 指标（60 秒窗口） | 值 |
|---|---|
| 入口记录 | 20954（349.5 条/秒） |
| 入口丢弃 | 0 |
| 采样入口积压最大值 | 93 ms |
| Trader cgroup 平均 CPU | 0.14 核 |
| 真实发送尝试 / 确认 / 失败 | 0 / 0 / 0 |
| 无发送请求编码 | 1034 次，编码拒绝 0 |
| 留存 WAL 净变化 | −43 MB（段回收在进行） |
| 完成决策 | 0；Unknown 11259 |

## 未覆盖

- 公共 Shadow 的授权字段为空，控制 Learner 不发布 `ControlSnapshot`（拒绝原因 `risk mandate incomplete`），Trader 决策为 `Unknown: no applicable economic control snapshot`。经济决策链需要账户 Shadow。
- 模型每隔数秒切换一次，`model/` 下每次切换保留一份审计副本，当前没有回收。
- 多小时资源趋势、受控重启后的恢复、评价终点之后的行为均为 NotVerified。

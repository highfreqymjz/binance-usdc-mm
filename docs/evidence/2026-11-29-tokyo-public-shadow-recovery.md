# 2026-11-29 东京 BTCUSDC Public Shadow 恢复验收

实例 `binance-BTCUSDC-shadow-c7662fd23af7`。配置 SHA-256 为 `441a5d34e410c0406b1dfda698c22ddd400cd53ae033ff238daac6afa0db6656`。实例没有私有账户订阅、账户观测、执行驱动或控制套接字。配置中的评价终点为 **2026-11-30 07:52:49.971279741 UTC**。

## 重启前

Trader 和 Learner 从 2026-11-29 07:52:51 UTC 运行至 16:43:53 UTC 抽样，systemd 自动重启次数均为零。实际运行的两个可执行文件 SHA-256 均为 `f8740e40f11481b688be75a711357f45d5776382a0a5e10cb26b6f128152e6e5`，发布 `c7662fd23af70d2638dea50fd795f805f3045c0cf27a0226aba553c1727dd4a9`，构建提交 `5eb7e5e792a12d095cdea694312dfb17e9d659af`。

16:38:22 UTC 起使用 `mm-check-shadow.py --market-only --seconds 60`。盘口有效，五路公共流齐全。公共行情和 Learner 水位继续推进，模型停在 epoch 195。Trader 已安装模型的市场状态报告 `best prices outside known coverage`，兼容切换拒绝原因为 `model switch requires a healthy epoch`。聚合成交流保留 `aggregate_trade_gap`。

| 指标 | 60 秒观测 |
|---|---:|
| 入口记录 | 28,497，474.55/s |
| 入口丢弃 | 0 |
| 最大采样入口积压 | 118.53 ms |
| Trader / Learner cgroup 平均 CPU | 0.180 / 0.075 核 |
| Trader / Learner 末次进程 RSS | 51,900 / 43,696 KiB |
| 无发送请求编码 | 1,004，16.72/s |
| 编码拒绝 / 发送尝试 | 0 / 0 |
| 留存 WAL 净变化 | +32,723,984 B |
| 完整经济决策 / Unknown | 0 / 4,698 |

16:43:53 UTC，已提交 Core WAL 水位 26,010,637，公共 Learner 实时水位 26,009,024，公共 Learner 耐久检查点水位 26,008,295，控制 Learner 实时水位 26,008,880。控制 Learner 当时已发布模型的构建切面为 608,860。留存 WAL 199,354,489 B，两个 Core 检查点为 246,688 B 与 245,970 B，196 个独立模型 JSON 合计 887,549 B。

## 保留与恢复合同

新发布以当前模型的 epoch 与摘要及当前控制快照摘要匹配独立 JSON。Core 检查点完成校验后回收其余副本。Core 的保留检查点与 WAL 安装、切换事件保存完整模型及快照，恢复与两个 Learner 从这些记录读取。WAL 保留边界仍受两个 Learner 的耐久确认及最旧保留 Core 检查点约束。

首次安装仍以精确 WAL 链摘要及公共成交覆盖校验初始化。映射随最早允许的安装状态序号淘汰，已安装模型时保留当前追加切面。公共流恢复后，仅在能建立新历史起点且现有退休检查通过时，才清除跨缺口的旧后验并等待新初始化。未完成的重连和深度重建继续走原有恢复路径。

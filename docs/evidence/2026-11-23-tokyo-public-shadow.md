# 2026-11-23 东京主机：公开数据 Shadow 与公共市场学习器

范围：Shadow 验收合同的 S0/S1（公开数据、无账户、无密钥、无订单）以及公共市场学习器的七项验收。**不含**任何模型安装、QVI 决策、自身成交或收益结论；Gate 0（#262）要求的真实研究资金、最大亏损、最大库存与 Reduce 律仍未提供，S3–S5 未开始。

主机：AWS Lightsail 东京，2 vCPU / 1.9 GB，Ubuntu，glibc 2.39。产品 BTCUSDC（Binance USD-M，live 公共流）。每次修复都作为新发布并排安装、以新实例运行；`/opt/mm/current` 未切换，写入中的实例从未被替换二进制。配置由 `mm-mkconfig.py` 从 `examples/binance-shadow.json` 与 `examples/public-learning.json` 原样生成（窗口 200 000 收据、首拟合 60 000 条、评分 20 000 条），未为主机缩小。

## 实例与发布

| 实例 | 源码 SHA | 发布 ID | 用途 |
|---|---|---|---|
| shadow-a | fe2d5029 | f678b9d54bf6… | S0/S1，无学习器 |
| shadow-b | a39462ef | e6a748c4aa57… | 学习器首版（#268） |
| shadow-c | 9a9a866a | 8c207c927826… | 学习器恢复修复（#269） |
| shadow-d | dee20a48 | 677b73a77d8c… | #270、#271 之后的复验 |

shadow-d：`config.json` sha256 `7e699560dc08ad1d27734dc3804a1277219f4fa01c52940571eeeddee061637c`；预检 `config_sha256` `aa975dc51a2a23f62f95054b9b41b1e7e20509c0461b3b3b34dbd12319c12f02`，`transport_enabled=false`、`model_lifecycle_configured=false`。发布的 `target_runtime_verified=false`（Mac 交叉编译，本记录即目标机运行证据）。

## S0/S1：Trader（公开采集）

| 项 | shadow-a 首次 | shadow-a 重启后 | shadow-d 首次 | shadow-d 重启后 |
|---|---|---|---|---|
| 运行时长 | 21 分 | 12 分 | 35 分 | 10 分 |
| 日志记录数 | 282 218 | 59 222 | 471 109 | 26 407 |
| failures | 0 | **26** | 0 | **0** |
| clock_jumps | 0 | **1** | 0 | **0** |
| 最大入口滞后 | 0.81 s | 0.54 s | 0.53 s | 0.35 s |
| 峰值 RSS | 50 MB | 49 MB | 51 MB | 49 MB |
| 干净停止 | 是 | 是 | 是 | 是 |

- 启动到盘口有效需 5–10 分钟：公共请求预算的 `ws-connect-5m` 自举窗口，每次启动/重启都要等。
- `wal-verify --full-replay`：shadow-a 283 664 条、4 个检查点；shadow-d 500 199 条、2 个检查点；均 `consistent=true`、无缺口、无残尾，全量回放约 41 秒。
- 重启后缺口被标注（`aggregate_trade_gap`、`connection_changed`），不静默拼接。

在 shadow-a/b/c 上暴露并已修复（#270），shadow-d 复验：

1. **检查点从未完成**。离线写检查点的任务每一轮循环都被取走，线程还在写时接收端就被丢弃，`checkpoint_finish` 不执行：retained=2 却留下 4–5 个检查点，Core 段从不归档。shadow-d：始终只留 2 个检查点。
2. **重启后公共连接存活记录被拒**。`public/transport` 的 epoch 取进程内连接号，重启后低于日志中的 epoch，每 15 秒两条 `canonical source epoch regression`。shadow-d 重启后 10 分钟 0 条。
3. **启动回放被报成时钟跳变**。恢复时的日志回放（约 42 秒）触发 `clock_jump`，重置公共请求并标记权威不可用。shadow-d 重启后 `clock_jumps=0`。

## 公共市场学习器（七项）

shadow-d，学习器为独立 systemd 单元（`MemoryMax=1200M`、`Nice=19`），只读 Trader 的 Core WAL。

| 验收项 | 结果 | 证据 |
|---|---|---|
| 按 WAL 顺序连续消费 | 通过 | 水位 60 682 → 121 148 → 181 316 → 241 729 → 301 988 → 362 389，逐切点链哈希核对；接受 359 919 条 |
| 在线估计并带来源 | 通过 | 4 次拟合，各有候选文件（WAL 序号、数据集哈希、训练/留出事件数、留出得分与泊松基线） |
| 前瞻评分 | 通过 | 候选 `36d74de5…` 拟合后在线评分：买 2830、卖 3781 个事件 |
| 更新/再评估 | 通过 | 挑战者 `1409b90b…`：1481 个后续事件上 2277.927 对 2288.676，保留在位；挑战者 `3090a1c0…`：1247 个事件上 1152.866 对 1258.881，保留在位 |
| 重启不重不漏 | 通过 | 首个候选后 `kill -9`：重启保留候选、计数 60 038 不变、窗口由 WAL 重建；36 万条规模再次重启：2 分钟重建出 359 919 条、买卖事件 [3579, 4096] 与检查点一致（含 4 个拟合切点） |
| 隔离 | 通过 | `kill -9` 与真实 cgroup OOM（两次）期间 Trader 持续 active、0 failures、RSS 约 40 MB |
| 不作经济结论 | 通过 | `economic_qualification` 恒为 `none`；无 ModelRelease、无 Proposal |

学习器先后暴露并修复的问题：候选在 kill 后丢失、重启因请求预算就绪标志未恢复而退出（#269）；窗口检查点在约 12 万条时超过 512 MiB 上限导致进程退出、重启读回需约 1 GB（#271，窗口不再落盘，改存各代起点的 WAL 书签，检查点 137–379 KB）。

## 未通过/未验证

- **正式窗口在本机内存不足**。窗口每条记录约 3.1 KB 内存：18 万条 563 MB，30 万条 925 MB，36 万条 1.11 GB，约 42 万条时被 `MemoryMax=1200M` 杀掉；重启重建后在下一次推进时再次 OOM，形成循环。正式配置（当前代 20 万收据 + 保留的已关闭代）需要约 1.3–1.9 GB。需要压缩窗口记录的内存表示（每条收据的 run/source/哈希字符串与小分配）或更大的学习器主机；配置不缩小。
- **Core WAL 体量**：约 67 MB / 3–4 分钟（约 20 GB/天），实例预算 20 GB。归档删除阈值是操作者设置（`core_archive_retention` 未设即全保留）；且学习器窗口仍从日志开头算起时不归档任何 Core 段。长时间运行前须设定归档保留策略。
- 拟合的衰减率停在声明延迟给出的上界（200/s）；已判定的两个挑战者均未胜出，第三个在评分期内因学习器 OOM 没有结论。只说明公共主动成交强度的预测比较在运行，不构成任何执行或收益资格。
- runlog 只保留 30–60 秒调试窗口（设计如此），启动期事件需现场读取或看 incident。
- 未执行：长时间 soak、IP/TLS/代理与 451/403 检查的独立记录、cgroup/ACL 的正式单元文件（学习器用 `systemd-run` 临时单元）、S2 以后各门。以上均 NotVerified。

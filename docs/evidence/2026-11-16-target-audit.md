# 目标主机只读审计 — 2026-11-16（America/New_York）

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

> 证据索引（2026-11-20）。目标机的只读观察范围，供确定当时可用运行证据。 下文的日期、SHA 和运行结果按原记录解释。[当前实施状态](../IMPLEMENTATION_STATUS.md)

审计时间：2026-11-17 00:27–00:30 UTC，即 2026-11-16 19:27–19:30 EST。目标为用户明确确认的 `ubuntu@13.114.88.41`。使用用户指定的 SSH 密钥认证，未复制或输出密钥内容。仅执行只读命令；未安装软件、构建、启动/停止服务、切换发布、修改配置或发送交易请求。未读取账户凭据或私有环境文件。

本记录核对的是远端已安装旧发布，不能作为本地未提交修改已经部署的证明。

## 当前发布身份

| 项目 | 实际读取值 |
|---|---|
| current | `/opt/mm/releases/348aa9832d46a67e6ae26002c3bb736194e9a6985af752b3be38e161a98413ba` |
| manifest schema | `mm-release-v1` |
| source_commit | `7a101e15c1973b7cfc551a5e8b15c6f785415ed5` |
| source_clean | `true`（发布清单声明） |
| built_at | `2026-11-16T04:43:19Z` |
| Cargo.lock SHA-256 | `0c3a11cf9d3a19576fee3b392e33ae873d6ab1bcf6faf7d29e04ee4cc5939d47` |
| model_release_sha256 | `null` |
| build compiler | `rustc 1.99.1 (58cf8f9c3 2026-10-13) (cargo-zigbuild cross)` |
| build target | `x86_64-unknown-linux-gnu.2.39` |
| manifest SHA-256 | `348aa9832d46a67e6ae26002c3bb736194e9a6985af752b3be38e161a98413ba` |
| exchange-connectors SHA-256 | `f87f9dc52b81aea083c2e3b19cf5485e2fb8ba4146cc915eb8ce32f3d6508010` |

`sha256sum` 实际读取的 manifest 与 release 目录身份相同；实际二进制 SHA 与 manifest 中对应条目相同。本轮没有重新验证清单中全部文件，也没有重新构建验证 source_commit 到二进制的可复现性。清单中的编译器版本是构建来源记录，不证明目标机安装了该编译器。

## 服务和实际状态

`systemctl list-units --all 'mm-*'` 仅列出 `mm-shadow@binance-BTCUSDC.service`，状态 `active/running`，描述为公开数据、无账户、无订单。启动时间 `2026-11-16 21:10:06 UTC`。主 PID `143113` 为 bash 启动器，子 PID `143120` 为 `exchange-connec`。审计未检查进程环境变量。

systemd journal 的最近启动信息包括：

```text
Scheduled restart job, restart counter is at 8.
Started mm-shadow@binance-BTCUSDC.service - Shadow Run binance-BTCUSDC (public data, no account, no orders).
shadow: ModelUnavailable: no ModelRelease configured; public read-only collection
```

`status.json` 在最终读取时的非秘密状态摘录：

| 字段 | 实际值 |
|---|---|
| semantic | `process_alive` |
| continuous_model_hash / continuous_time / model_version | 均为 `null` |
| unknown_model_errors | `["model_missing"]` |
| halt_reasons | `["public_ingress_overload", "reconciliation_required"]` |
| book_valid | `false` |
| public_age_ns | `4658060357`（约 4.658 秒） |
| readiness_disposition / last_action_readiness / supported_value_nodes | 均为 `null` |
| active_orders / pending_commands / unknown_commands | 均为 `0`（该公开 Shadow 的本地状态） |
| model_unavailable / model_fault | 均为 `null` |

`model_unavailable=null` 与日志的缺少模型信息并不构成模型可用性证明；本次实际没有模型 hash、模型时钟或就绪判定。该进程是正在运行的公开采集服务，不能记为已合格的完整决策 Shadow。本地订单计数为零也不能替代真实账户核账。

## 资源及日志

| 项目 | 实测 |
|---|---|
| 内核 | Linux `7.0.0-1014-aws`，x86_64 |
| CPU | Intel Xeon Platinum 8259CL @ 2.50GHz；2 vCPU，1 core / 2 threads |
| RAM 总量 | `1998577664` bytes（约 1.86 GiB） |
| MemAvailable 初次采样 | `1520910336` bytes（约 1.42 GiB） |
| swap | `0` |
| 根文件系统总量 / 可用 | `61285326848` / `30203723776` bytes；使用率 51% |
| Shadow cgroup MemoryPeak | `1304911872` bytes |
| Shadow cgroup MemoryCurrent 最终采样 | `1016848384` bytes |
| cgroup anon / file / kernel | `23367680` / `959459328` / `33574912` bytes |
| cgroup memory.max | `max`，未观察到专用内存上限 |
| 子进程累计 CPU | `56.6%`（ps 累计平均，不是区间采样） |
| 子进程 RSS | `34292` KiB |

cgroup 的大部分内存为文件页缓存，不能把整个 cgroup 用量视为不可回收的进程堆。另一方面，无 swap、现有入站过载和未测量的 Rust 编译峰值使得在同一实例上增加编译负载仍有风险。

观察到的日志/证据路径：

- systemd journal：`mm-shadow@binance-BTCUSDC.service`，`StandardOutput=journal`。
- `/var/lib/mm/binance-BTCUSDC/status.json`。
- `/var/lib/mm/binance-BTCUSDC/core.wal`，初次列举 `67108127` bytes。
- `/var/lib/mm/binance-BTCUSDC/evidence.wal`，初次列举 `67108365` bytes。
- `/var/lib/mm/binance-BTCUSDC/alerts.jsonl`。
- `/var/lib/mm/binance-BTCUSDC/runlog/`；最新文件为 `runlog-1794863421708-143120-000003.ndjson`。

从最新 runlog 提取最后一组同一 wall_ms `1794875432778`（2026-11-17 00:30:32.778 UTC）的计数与尾延迟：

| 阶段 | count | p50 ns | p99 ns | p99.9 ns | max ns |
|---|---:|---:|---:|---:|---:|
| ingress_lag | 156 | 134217727 | 228154009 | 228154009 | 228154009 |
| session_apply | 156 | 524287 | 33554431 | 35115532 | 35115532 |
| evidence_append | 156 | 16383 | 4653565 | 4653565 | 4653565 |
| wal_commit | 7723 | 511 | 2047 | 16383 | 6794379 |
| receive_to_decode | 3 | 2097151 | 14549462 | 14549462 | 14549462 |
| receive_to_book | 3 | 4194303 | 18232653 | 18232653 | 18232653 |

同组 `ingress_batch`：4 batches、156 records、最大 batch 153、21 core fsyncs、19 evidence fsyncs。这些是日志现有小窗口摘要；尤其收包到盘口只有 3 条样本，不是长期性能资格、完整端到端决策延迟或新实现的基准。

## 构建工具链核对与结论

非交互 ubuntu shell 中 `command -v rustup rustc cargo cc gcc clang ld pkg-config` 的逐项检查均无路径输出。`/home/ubuntu/.cargo/bin/{rustup,rustc,cargo}` 不存在；显式执行该目录的 rustup/rustc/cargo 未成功。

对 `/opt`、`/home/ubuntu`、`/root`、`/usr/local`、`/tmp`、`/var/tmp` 做最大深度 5 的仅文件名搜索，没有发现实际 `rustup`、`rustc`、`cargo` 文件；前四个根还检查了 `gcc` 和 `clang`。`dpkg-query -W rustc cargo rustup gcc clang build-essential` 六项均返回未安装。搜索范围之外或非标准名称的工具链未核查，不能声称全盘不存在。

**当前证据不支持立即在该机安全执行 Linux 构建。** 已知标准构建工具缺失，Shadow 已有入站过载，主机无 swap，仅有约 1.42 GiB 可用 RAM，且未测量本项目 Linux 构建峰值。隔离目录只能避免覆盖现有发布，不能隔离 CPU、I/O 或 OOM 风险。

后续可优先在独立 Linux 构建机生成锁定源码、Cargo.lock、工具链和目标 ABI 的构建产物，再在目标机执行只读校验。若必须同机编译，应先单独明确安装与资源隔离方案，在服务之外的独立目录，以单任务和严格 CPU/I/O/内存约束执行，并确认编译不会挤压现有采集。以上仅为评估，没有执行任何安装、构建或远端变更。

## 本地敞口计量修复的只读复核

本轮同时复读本地 `State::apply_scoped`：除正常收包与应用间隔的分段累计外，现已对迟于其他来源应用的事实增加 `abs(q_new - q_old) × (before_clock - receive_ns)` 的保守补收；使用 checked addition，迟到平仓不退还已消耗预算。此前遗漏的历史区间已有明确处理。本段为源码审查，目标机仍运行上述旧发布，不表示已远端验证或部署。

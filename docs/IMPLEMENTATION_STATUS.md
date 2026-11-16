# 实施状态（2026-11-16）：已合并源码与证据分级

唯一目标规范为 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)；多 Agent 唯一写入责任、并行批次与验收包见 [AGENT_IMPLEMENTATION_PLAN.md](AGENT_IMPLEMENTATION_PLAN.md)；总控 [#107](https://github.com/highfreqymjz/binance-usdc-mm/issues/107)。本页只是**现状快照**，不改变最终设计，也不是资金授权。历史目标机数据不可套用到新代码。

## 本次审查身份

- 起始 main：00cde1428e5fb771acdcb0cf405b1c7ddabd004c；设计更新提交 3e81256721150f5a69fd67df18d5b8d517a2b0f3；并行计划提交 34317a6889c61f441940b2af017f4e71418108a3。Agent 开工必须重新 fetch 最新 main/PR，以上 SHA 是本次审查来源，不是永久基线。
- 未合并 [PR #145](https://github.com/highfreqymjz/binance-usdc-mm/pull/145)，head 776e5b650558cd072abf38f76e60b14ab45c3cb2；A1 共同因子、A3/A4、可变间距、Trade-ID 配对、隐藏生效及部分风险修复**不能当作已进入 main**。
- 目标东京服务器只有较早 2026-11-15 **没有 ModelRelease 的 public Shadow** 记录（下方历史附录）；没有经本次查阅确认的最新代码 + 完整 ModelRelease + QVI Shadow + P99.9 完整报告。
- 没有经本次查阅证实的 Real 真账户 Maker=0、所有订单/保护/核账安全验收，也没有可清算财富盈利证据。所有未实测项保持 NotVerified。

## 当前功能与最终缺口

| 模块 | 已有代码（不代表实测通过） | 待关闭 Issue |
|---|---|---|
| 两 crate/模式 | mm-core + exchange-connectors；Shadow/Real/Watchdog 与不可变安装脚本；mm-sim/CI 已移除 | #91 不可变模型共享及精简；#109/#112 正确启动权限和发布 |
| Core 事务 | 单写者、State.clone、Raw/Core WAL 屏障、Risk/Routine/Safety 与 Group Commit | #91/#54 保持 WAL 序列语义的 Artifact 共享、恢复与目标机 sync 尾延迟 |
| Binance Facts | 公共 L2、市场/账户 REST、auto_recovery；binance_mode 已硬拒绝 autoAddMargin!=false | #108 全动态来源/失效、外部配置修改、marginAsset/账户；#55 因果多来源 |
| 联合模型 | Hawkes、有限后验、生存漂移、Release Builder；#145 有进一步隐藏执行与配对修复 | #96/#55 单一 K、H^(θ)、无消息条件观察、部分 Fill/通知、真实统计资格 |
| QVI | Fixed T、V/Ŵ/Û、残差、数值生成元及候选框架 | #110/#56 A1–D2 全部适用条件、冲量时机/随机步数、非凸合法域、完整多档/多数量和 scope gap |
| 财富/路径风险 | 自融资账务、费用/Funding、部分风险锁存、当前退出深度门槛 | #58/#110 联合 Mark/库存/保证金首次越界/强平、真实终端 T 后 g 的上下界 |
| 自身学习 | 公共 export-training、真实 export-action-evidence、动作留出及成熟标签代码 | #96/#111 真实联合经济资格、删失/条件价格，二元 Fill 评分不足以证明完整动作 |
| Execution | 命令 FSM、Sender、Authority.guard、Watchdog/Deadman/恢复基础 | #54 端到端远端 UNKNOWN/fencing/核账；#112 Real launcher private 配置矛盾 |
| 日志与性能 | Stage marks、Value-only、一些缓存，60 秒 Incident Ring | #91 深度复制消除；#111 普通 Debug/长久学习恢复/P99.9；#110 离线节点与 RSS |
| Release | verify-release、Immutable deploy、模型/值/证据哈希 | #112/#96 时间/状态/资格覆盖与旧订单迁移原子激活；最新 Linux Shadow 验收 |
| 总交付 | §16 全局准入合同和全部开放 Issue | #107 全部源码 SHA、数学、统计、Linux/账户/保护证据同时关闭 |

## 已有能力与新增任务的明确区分

1. binance_account::binance_mode() 已检查 canTrade、one-way、single-asset、ISOLATED、isAutoAddMargin=false；auto_recovery::Proof 调用真实 AccountConfig 和 SymbolConfig。剩余为运行中账户变化、新鲜度及 marginAsset/逐仓资产的真实核验，**不要重造模式校验器**。
2. fencing.rs 已有独占文件锁、Term/Lease、Authority::guard；异步发送再次 guard。剩余是远端可能已发送请求的安全语义和锁持有/延迟实测；不复制一套 mmap epoch。
3. Journal 已有有界 Group Commit 与 Raw→Core 屏障；durable_sync 调用 sync_all。是否要独立异步 WAL writer 要先看真实 P99.9，不得一律给 Cancel/Reduce 豁免持久化。
4. #145 的修复未进 main；定理证明、数值差异估计、现实模型统计资格和完整系统经济准入是四种不同证据。
5. Engine::commit 事务式克隆 State，State 当前包括大型 Artifact/ValueFunction。存在模型规模相关深拷贝源码风险，但尚未实测具体毫秒；建议 #91 先保留事务并共享不可变 Release。

## Issue / 多 Agent 任务索引

| Issue | 唯一职责 |
|---|---|
| [#91](https://github.com/highfreqymjz/binance-usdc-mm/issues/91) | 代码所有权、共享不可变 Artifact、旧代码收敛 |
| [#108](https://github.com/highfreqymjz/binance-usdc-mm/issues/108) | 实际交易所权威事实、来源/有效期、账户配置 |
| [#55](https://github.com/highfreqymjz/binance-usdc-mm/issues/55) | 完整 Canonical/因果观察入口 |
| [#96](https://github.com/highfreqymjz/binance-usdc-mm/issues/96) | 单一联合 K、长期 Bayesian 与真实执行学习 |
| [#110](https://github.com/highfreqymjz/binance-usdc-mm/issues/110) | 净财富 QVI、全动作、数值界、模型计算性能 |
| [#58](https://github.com/highfreqymjz/binance-usdc-mm/issues/58) | 单一自融资财富、路径风险与终端 g |
| [#54](https://github.com/highfreqymjz/binance-usdc-mm/issues/54) | Durable/Execution/UNKNOWN/Fencing/Watchdog |
| [#111](https://github.com/highfreqymjz/binance-usdc-mm/issues/111) | 60 秒 Debug、真实长期订单证据和尾延迟 |
| [#109](https://github.com/highfreqymjz/binance-usdc-mm/issues/109) | 一个硬无发送的完整 Shadow |
| [#112](https://github.com/highfreqymjz/binance-usdc-mm/issues/112) | Linux 发布、身份/激活、升级/回滚 |
| [#56](https://github.com/highfreqymjz/binance-usdc-mm/issues/56) | 定理、反例、有限 Core 不变量与独立验收 |
| [#107](https://github.com/highfreqymjz/binance-usdc-mm/issues/107) | §16 总控和证据齐全后的最终关闭 |

## 历史真实目标机运行证据（严格限定到当时环境）

历史开发分支/草稿 #115 的行为不能自动用于现在 main；相关背景见 [INTEGRATION_REVIEW_20261115.md](INTEGRATION_REVIEW_20261115.md) 及 GitHub 对应 SHA。以下原始历史记录仅供识别待复现的目标机真实情况，不是最新模型通过的依据。

## 目标服务器实测（2026-11-15，东京 Lightsail，2 核 / 1.9 GB）

- 安装：`mm-install.sh --no-build`；`mm-preflight.sh` 全部 PASS（chrony 偏移 2 µs；wal-bench 19 034 records/s，commit p99 10.4 ms）。
- 实例 `binance-SOLUSDC`：配置由真实 `exchangeInfo`（sha256 `8707139a…`）生成；`mm-shadow@binance-SOLUSDC` 运行 `shadow`，无 Release，runlog `gate_blocked_model_unavailable`，退出报告 `"model":"ModelUnavailable: no ModelRelease configured"`、`failures: 0`、`clean_shutdown: true`。
- 发现并修复：公开流每 45–55 s 误判"book snapshot timeout"断线重连（Binance 快照走 REST，`book_ready` 却只认旧 Kraken 格式的 WS 帧）。修复后 5 分钟内单连接、无重连。启动时偶发一次 `snapshot bridge missing`（REST 快照落后于 WS 流），重连后恢复。
- 恢复修复：带 `RepairTorn` 的 resume 原先在只读身份检查处就被撕裂尾记录拒绝，永远走不到修复（main 上 `daemon_wal` 已失败）；`Engine::inspect_state` 改为按配置的尾策略只读到最后完整记录。
- 本机内核处理延迟（runlog `latency_session_apply`，10 s 窗口）：p50 0.13 ms、p99 4.2 ms；这不是 Receive→Proposal 全链路，没有模型时也没有 Proposal。
- 存储：约 10 GB/天；配置上限约 36 GB（archive 32 GiB + 在位 WAL 2+2 GiB + runlog 256 MiB）。

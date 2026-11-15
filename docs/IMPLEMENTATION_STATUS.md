# 实施状态：目标与当前 main 的真实差距

本页依据 2026-11-15 分支 `feat/107-one-shadow` 的源码与东京服务器上的实际 Shadow 运行（见文末）；**未连接真实账户、未发送任何订单**。此处所有“已存在”仅指源码结构/入口存在；不能自动提升为可用、已校准、已实测、可盈利。唯一最终目标是 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)。

## 目前仍存在的代码及缺口

| 系统边界 | 代码已存在 | 相对最终设计尚未完成 |
|---|---|---|
| Cargo workspace | 只有 `mm-core`、`exchange-connectors` 两个 crate；`mm-sim` 已删除，必要的导出/校准迁入 `exchange-offline` | — |
| 公开 Binance | 协议/WS/REST、Snapshot/Delta、部分账户查询、Session、Canonical Book、WAL 和 Recorder | 所有能够通过 Binance 官方 API 获取的动态规则/费用/资金/订单/低频事实没有完成统一的来源/有效性/缺失处置准入 |
| Shadow 现状 | 唯一 `shadow` 模式 + 唯一 `mm-shadow-run`/`mm-shadow@`：无 Release 时只读采集，runlog 与退出报告写 `ModelUnavailable`；有 SHA 绑定 Release 时 no-send QVI 候选写 runlog；`real`为 Real 入口 | 完整联合 Release 缺真实校准及误差证据，所以目前只能以 `ModelUnavailable` 只读运行；60 秒滚动日志未做 |
| QR-Hawkes / Bayesian / QVI | 联合观察/后验/局部控制、价值函数与库存/资金/风险代码已有重要结构 | 真实可识别的联合标记、动作条件执行-价格-财富核、完整继续价值、受约束高成交量目标，以及每层价格/数量/层数/TTL 自适应闭环尚未实证验收 |
| 参数及模型发布 | `exchange-offline export-training → warmup-build → build-release → verify-release`，`mm-warmup@` 在服务器上编排并加载；准入看真实留出段评估（`Qualification`），不看结构 | v1 只覆盖每侧 1 槽、1 手；自有延迟/成交毒性未识别（Real 不放开）；多层挂单、Θ 后验学习、真实订单反馈闭环未做 |
| Real 执行 | 真实 Binance 下单接口、账户/私有流、命令 FSM、WAL/fencing、watchdog 与部分恢复代码 | 实际账户手续费、限制、真实自有成交/取消竞态、Deadman、全面 Cancel All/条件订单、UNKNOWN、重启、独立保护与残余仓位退出未获端到端验收 |
| 延迟和日志 | 原始证据和运行日志/WAL、目标主机部署脚手架 | 全阶段 receive→proposal→send/ACK 计时、P99/P99.9、60 秒滚动 Debug、独立 Incident Bundle/自动误差归因未完成 |
| 部署 | 单 Shadow launcher/unit；`mm-install.sh` 只装 `exchange-connectors`、`exchange-offline` 与脚本；`mm-mkconfig.py` 可写入标明为运维假设的 Shadow 费率表 | 受权 Real、不可变版本包、独立 watchdog 安装升级闭环未完成 |
| 代码清理 | 已删除 `mm-sim`、`venue_double`、虚拟执行 E2E/kill 测试、合成 Release fixture 及其测试、数值 Oracle 测试、`core-kernel`/`core-model`、合成示例、`scripts/`、`deploy/tests/`、`tools/market-census`、`RUNTIME_BOUNDARIES.md`；回环/合成场景测试（bounded_recovery、stream loopback、reconnect budget、egress_halt、session_ingest、replay_acceptance、hot_path_performance、observed_kernel）；旧格式兼容（`BMMWAL01` WAL、checkpoint state-v1..v11、无 schema Release、旧 CTMC 包装、`observation_bridge` 与旧 `batch_signature`，取自 PR #105） | 保留：官方文档协议帧、真实录制帧、WAL/journal 恢复、费率合同、出站门控、safe_exit 等 Core 安全不变量；`examples/binance-service.json` 等合成配置仍被源码内单元检查引用 |

## 不得使用的验收替代品

- 不能用合成市场、Paper 账户、虚拟 ACK/Fill/订单、回测 PnL、独立 Oracle/Replay/Fault Harness 或刚好能通过测试的简化 Release 声称生产链完成。
- Mathematica 证明只能支持数学命题，不能证明 Rust/协议/状态机/真实账户已正确。必要生产 Core 的数值守恒、硬安全拒绝与 WAL 恢复仍必须在真实目标环境核验。
- Shadow 候选成交量、报价触达、假设 markout 不算账户实际交易、真实费用后盈利或容量。
- **Maker 费率必须由实际账户查询且为零**；不能用 Binance 宣传、fixtures、默认数值替代。其他动态 Binance 数据依 §2 获取。
- 用户未批准资金/风险/退出方案前，任何 GitHub issue、PR、Shadow 结果不允许真实下单。

## 唯一交付顺序

| 优先级 | 目标 | 主要设计条款 |
|---|---|---|
| P0 | 仅两 crate、两种模式，删除模拟器/独立回放，统一 Shadow 与部署入口 | §1、§14、§17 |
| P1 | Binance 动态权威事实、真实信息流、完整因果观测 | §2–3、§9 |
| P2 | 真实模型预热/冻结发布、QR-Hawkes/Belief/QVI 完整联合核 | §4–9 |
| P3 | 高质量成交量目标、联合自适应层数/价格/数量/TTL、风险准入 | §7、§10–13 |
| P4 | 独立保护/自动撤单、真实订单与账务恢复、分段延迟、60 秒日志/异常分析 | §12–15 |
| P5 | 可重现 Linux 发布、目标机真正 Shadow、用户授权 Real、真实经济/容量证据 | §14–16 |

**唯一总控 [#107](https://github.com/highfreqymjz/binance-usdc-mm/issues/107)**。新增明确 owner 的目标工作：[#108](https://github.com/highfreqymjz/binance-usdc-mm/issues/108) Binance 动态 ExchangeFacts、[#109](https://github.com/highfreqymjz/binance-usdc-mm/issues/109) 单一 Shadow/预热、[#110](https://github.com/highfreqymjz/binance-usdc-mm/issues/110) 受约束成交量/每层自适应 TTL、[#111](https://github.com/highfreqymjz/binance-usdc-mm/issues/111) 延迟/60 秒日志/异常留证、[#112](https://github.com/highfreqymjz/binance-usdc-mm/issues/112) Linux 不可变部署/保护与升级。已有非冲突工作：[#96](https://github.com/highfreqymjz/binance-usdc-mm/issues/96) 联合模型、[#55](https://github.com/highfreqymjz/binance-usdc-mm/issues/55) 因果观测、[#57](https://github.com/highfreqymjz/binance-usdc-mm/issues/57) QVI、[#54](https://github.com/highfreqymjz/binance-usdc-mm/issues/54) 执行恢复、[#58](https://github.com/highfreqymjz/binance-usdc-mm/issues/58) 真实账户/运维、[#91](https://github.com/highfreqymjz/binance-usdc-mm/issues/91) 旧清理。旧 Issue 中任何“保留 simulator、Oracle、CI、模拟 Fill”的要求被最终设计覆盖，不得作为有效完成判据。

## 证据声明

目前**没有证明完整 ModelRelease 已经用真实联合市场/自有执行样本校准、Shadow 连续运行达到目标尾延迟、Real 能在所有故障下核验清除残单、净收益经过真实账户验证**。真正的运行结果必须附代码 SHA、模型身份、目标服务器和账户允许范围，按实际证据更新本页，不能用文档提交代替。

## 目标服务器实测（2026-11-15，东京 Lightsail，2 核 / 1.9 GB）

- 安装：`mm-install.sh --no-build`；`mm-preflight.sh` 全部 PASS（chrony 偏移 2 µs；wal-bench 19 034 records/s，commit p99 10.4 ms）。
- 实例 `binance-SOLUSDC`：配置由真实 `exchangeInfo`（sha256 `8707139a…`）生成；`mm-shadow@binance-SOLUSDC` 运行 `shadow`，无 Release，runlog `gate_blocked_model_unavailable`，退出报告 `"model":"ModelUnavailable: no ModelRelease configured"`、`failures: 0`、`clean_shutdown: true`。
- 发现并修复：公开流每 45–55 s 误判"book snapshot timeout"断线重连（Binance 快照走 REST，`book_ready` 却只认旧 Kraken 格式的 WS 帧）。修复后 5 分钟内单连接、无重连。启动时偶发一次 `snapshot bridge missing`（REST 快照落后于 WS 流），重连后恢复。
- 恢复修复：带 `RepairTorn` 的 resume 原先在只读身份检查处就被撕裂尾记录拒绝，永远走不到修复（main 上 `daemon_wal` 已失败）；`Engine::inspect_state` 改为按配置的尾策略只读到最后完整记录。
- 本机内核处理延迟（runlog `latency_session_apply`，10 s 窗口）：p50 0.13 ms、p99 4.2 ms；这不是 Receive→Proposal 全链路，没有模型时也没有 Proposal。
- 存储：约 10 GB/天；配置上限约 36 GB（archive 32 GiB + 在位 WAL 2+2 GiB + runlog 256 MiB）。

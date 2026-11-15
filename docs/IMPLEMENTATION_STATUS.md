# 实施状态：目标与当前 main 的真实差距

本页以 **2026-11-14/15 GitHub 最新 main 的源码树和文件阅读**为依据重写，**未运行服务器、未编译、未连接真实账户或发送真实订单**。此处所有“已存在”仅指源码结构/入口存在；不能自动提升为可用、已校准、已实测、可盈利。唯一最终目标是 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)。

## 目前仍存在的代码及缺口

| 系统边界 | 代码已存在 | 相对最终设计尚未完成 |
|---|---|---|
| Cargo workspace | `mm-core`、`exchange-connectors`、**`mm-sim`** 三个 crate | 目标只允许前两者；`mm-sim` 及所有 CLI/依赖/研究测试应迁移必要功能后删除 |
| 公开 Binance | 协议/WS/REST、Snapshot/Delta、部分账户查询、Session、Canonical Book、WAL 和 Recorder | 所有能够通过 Binance 官方 API 获取的动态规则/费用/资金/订单/低频事实没有完成统一的来源/有效性/缺失处置准入 |
| Shadow 现状 | `exchange-connectors shadow` 有版本绑定且无发送能力的候选入口；`serve` 在公开配置下是 Recorder | **Recorder ≠ 决策 Shadow**；两个 Shadow 包装器和 systemd unit 待合并；完整联合 Release 缺真实校准及误差证据；目标“缺模型只读预热”尚未完工 |
| QR-Hawkes / Bayesian / QVI | 联合观察/后验/局部控制、价值函数与库存/资金/风险代码已有重要结构 | 真实可识别的联合标记、动作条件执行-价格-财富核、完整继续价值、受约束高成交量目标，以及每层价格/数量/层数/TTL 自适应闭环尚未实证验收 |
| 参数及模型发布 | 现有 `mm-sim-replay calibrate-release`、`exchange-offline build-release/verify-release` 等碎片 | 需要收敛到 Shadow 预热的唯一真实数据识别与显式模型 Release；公开 L2 无法提供未下单的自有 Fill/queue 标签 |
| Real 执行 | 真实 Binance 下单接口、账户/私有流、命令 FSM、WAL/fencing、watchdog 与部分恢复代码 | 实际账户手续费、限制、真实自有成交/取消竞态、Deadman、全面 Cancel All/条件订单、UNKNOWN、重启、独立保护与残余仓位退出未获端到端验收 |
| 延迟和日志 | 原始证据和运行日志/WAL、目标主机部署脚手架 | 全阶段 receive→proposal→send/ACK 计时、P99/P99.9、60 秒滚动 Debug、独立 Incident Bundle/自动误差归因未完成 |
| 部署 | `deploy/bin/mm-shadow-run` 与 `mm-decision-shadow-run`、两套 systemd、离线工具安装 | 没有已验收的单 Shadow/受权 Real、不可变版本包与独立 watchdog 安装升级闭环；现安装器仍安装 `mm-sim account-economics` |
| 代码清理 | CI/workflow 当前已删除，旧部分策略模拟已清理 | `mm-sim`、Replay/Oracle/故障虚拟执行、`venue_double`、重复研究/CLI/测试文件、部分 `tools/market-census` 与过期示例仍有遗留 |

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

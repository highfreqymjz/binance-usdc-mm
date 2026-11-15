# 当前实施状态（主干证据，不是设计目标）

审查基准：2026-11-14 远端 `main@aac379482aece0358b8f2c25898cffc956c0afa1`（本次清理基线）。设计目标以 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md) 为准。本页刻意不复制过去数十次变更日志：旧证据、已删除模块及当时测试结果在 Git 历史与已归档 Issue 中保留，不视为当前验收。

## 已确认的源码现状

| 层面 | 已存在 | 未完成 / 不得声称 |
|---|---|---|
| 单一代码所有权 | `mm-core` 拥有生产状态、账务、风险、联合模型与价值比较；`exchange-connectors` 提供 Binance 连接、Session、执行与恢复；`mm-sim` 仍为历史包名，当前主要负责离线真实证据导出、校准和独立数学/账务工具 | 源码职责划分并不证明整体端到端正确、低延迟或盈利 |
| 真实行情 | Binance 公共行情接入、Canonical Book、WAL、Reader、公开 Recorder/Shadow 脚手架 | 数据缺口、真实主机容量/延迟及持续采集还缺可复核验收 |
| 决策 Shadow | 独立 `shadow` CLI、no-send 模式、版本绑定的 `ModelRelease` 及结构准入；缺少完整模型会拒绝启动 | **不是现成可交易模型**。当前仓库没有已验证完整联合 Release；不能把 Recorder 叫完整 QVI Shadow |
| 数学内核 | QR-Hawkes、局部联合队列/执行 Bayesian、财富、QVI/继续价值、误差门与离线编译/有限数值工具的结构和部分代码 | 未交付完整可识别的联合核、实际执行隐藏状态校准、动作条件财富模型、全误差证书和独立数学证明。数学模块存在不等于计算链完整 |
| Release 与参数校准 | `mm-sim-replay export-training` 可从真实录制/WAL 导出观察；`calibrate-release` 按用户明确提供的 `Plan` + `Dataset` 执行；`exchange-offline build-release/verify-release` 为独立构建/验证入口 | **serve/shadow 启动时没有自动训练、没有后台 24/7 校准、没有首轮校准成功即自动发布或启动交易**。缺少标准的真实数据到完整联合 Release 的闭环 |
| 真实交易与恢复 | Binance 执行入口、命令 FSM、WAL/fencing、账户/私有事件处理和 watchdog 的代码已经存在；执行需要发布包和私有证据 | 未完成目标账户上的真实费用/最小名义/撤改部分成交、UNKNOWN/WAL/恢复、看门狗及紧急退出验收；任何资金使用必须单独授权 |
| 模拟回测清理 | 旧 synthetic market generation、虚拟 L2/L3 撮合、策略 runner、公开数据假设成交与模拟 PnL 计算主线已从当前活动源码移除 | 包名 `mm-sim` 和少数 `replay`/training_export 入口仍存在，它们现在是离线工具；数学 Oracle 与确定性故障向量仍必要，不能作为虚假交易收益 |
| 构建与运维 | Cargo workspace、独立 offline-tools feature、两个 Shadow 部署模板；GitHub CI/Dependabot 和独立 mm-census 常驻部署已从本次清理分支移除 | 所有构建、故障/数值检查和 Shadow 运行改由操作者在目标 Linux 服务器手动执行并留证；本次未运行测试，也无完整模型或实盘收入证据 |

## 固定开发边界

1. **不得开展策略盈利回测，不得恢复合成市场、假定 Queue/Fill、虚拟做市 PnL、Paper 仓位或反事实策略成交。** 只有完整真实账户事件与费用/资金费/退出可用于盈利结论。仅用公开数据不能推断自己的未发生订单是否成交。
2. **保留数学和安全验收。** 使用独立有限状态 Bellman/过滤/财富数值 Oracle 与精确故障时序（Post/Cancel/ACK/部分成交/UNKNOWN/WAL）检查实现正确性；这些非市场数据、不产生收益或盈利结论。
3. **区分实时状态更新与参数估计。** 实时程序每个合法事件/定时器更新 Hawkes 记忆、局部后验、持仓、剩余资源及有界 QVI 候选；未知参数用独立、可溯源的真实观察数据离线校准，经过验收及显式发布。首次完成校准不会自动开放资金。离线工具不可成为做市进程的在线依赖。
4. **禁止把源码检查冒充数学证明。** 数学恒等式、有限参考 Oracle、模型/真实事件识别、误差累计和经济结果分别留证；任何缺口标记 `Unverified` 或 `Unknown`。

## 唯一开放的交付入口

- [#96](https://github.com/highfreqymjz/binance-usdc-mm/issues/96)：完整真实校准联合模型、Release、数学与价值证明。
- [#55](https://github.com/highfreqymjz/binance-usdc-mm/issues/55)：观测合同和真实模型接线。
- [#54](https://github.com/highfreqymjz/binance-usdc-mm/issues/54)：执行、账务、撤单竞态、恢复与独立安全。
- [#56](https://github.com/highfreqymjz/binance-usdc-mm/issues/56)：独立数学与执行故障验收；不再以 GitHub CI 为交付项。
- [#58](https://github.com/highfreqymjz/binance-usdc-mm/issues/58)：真实账户准入、费用、运行与经济证据。
- [#91](https://github.com/highfreqymjz/binance-usdc-mm/issues/91)：文档/代码残留收敛和当前 PR 集成。

历史 PR #93、#100、#102 和 P12 Issue #101 已归档，不是待合并分支或实际获利证据。实际修改须注明 main 基准 commit SHA；服务器手动检查、授权与实际运行证据不能凭本页文字推定完成。

# 当前实施状态（主干证据，不是设计目标）

审查基准：分支 `feat/107-one-shadow`，基于 `main@dd85d2a`（#107 P0 收敛）。设计目标以 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md) 为准。本页刻意不复制过去数十次变更日志：旧证据、已删除模块及当时测试结果在 Git 历史与已归档 Issue 中保留，不视为当前验收。

## 已确认的源码现状

| 层面 | 已存在 | 未完成 / 不得声称 |
|---|---|---|
| 单一代码所有权 | workspace 只有 `mm-core`（状态、账务、风险、联合模型与价值比较）和 `exchange-connectors`（Binance 连接、Session、执行、恢复、服务与离线工具）；`mm-sim` 已删除 | 源码职责划分并不证明整体端到端正确、低延迟或盈利 |
| 真实行情 | Binance 公共行情接入、Canonical Book、WAL、Reader；Shadow 服务即真实采集入口（独立 Python Recorder 已删除） | 数据缺口、真实主机容量/延迟及持续采集还缺目标服务器验收 |
| Shadow Run | 一个 `shadow` 模式、一个 `mm-shadow-run`/`mm-shadow@`：无 Release 时只读采集并在 runlog/退出报告写 `ModelUnavailable`；有 Release 时 no-send QVI 候选写 runlog；结构准入拒绝不完整 Release | **不是现成可交易模型**。仓库没有已验证完整联合 Release；只读采集不能叫完整 Decision Shadow |
| 数学内核 | QR-Hawkes、局部联合队列/执行 Bayesian、财富、QVI/继续价值、误差门与离线编译/有限数值工具的结构和部分代码 | 未交付完整可识别的联合核、实际执行隐藏状态校准、动作条件财富模型、全误差证书和独立数学证明。数学模块存在不等于计算链完整 |
| Release 与参数校准 | `exchange-offline export-training` 从真实 evidence WAL/录制导出观察；`calibrate-release` 按 `Plan` + `Dataset` 拟合；`build-release`/`verify-release` 构建/校验 | 没有自动训练或自动发布。缺少从真实数据到完整联合 Release 的标准生成链（仍需手写 `ReleaseBuild` 模板），这是 P2 的主要缺口 |
| 真实交易与恢复 | Binance 执行入口、命令 FSM、WAL/fencing、账户/私有事件处理和 watchdog 的代码已经存在；执行需要发布包和私有证据 | 未完成目标账户上的真实费用/最小名义/撤改部分成交、UNKNOWN/WAL/恢复、看门狗及紧急退出验收；任何资金使用必须单独授权 |
| 模拟回测清理 | 已删除：`mm-sim` crate、虚拟 venue double、虚拟执行 E2E/kill 测试、合成 Release fixture 与依赖它的测试、数值 Oracle 测试、`core-kernel`/`core-model` 离线入口、合成示例、`scripts/`、`deploy/tests/`、`tools/market-census` | Core 内必要不变量检查保留；WAL 恢复、订单 FSM、UNKNOWN、fencing、watchdog 未删除 |
| 构建与运维 | Cargo workspace、`offline-tools` feature、一个 Shadow 部署模板；无 CI/Dependabot | 构建和 Shadow 运行由操作者在目标 Linux 服务器手动执行并留证；本分支只做了本机 `cargo check`/release 构建，未在服务器验收 |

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

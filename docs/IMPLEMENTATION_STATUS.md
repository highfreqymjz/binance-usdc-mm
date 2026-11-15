# 当前实施状态（主干证据，不是设计目标）

审查基准：2026-11-14 远端 `main@aac379482aece0358b8f2c25898cffc956c0afa1`。设计目标以 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md) 为准。本页刻意不复制过去数十次变更日志：旧证据、已删除模块及当时测试结果在 Git 历史与已归档 Issue 中保留，不视为当前验收。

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
| CI 与运维 | Cargo workspace、独立 offline-tools feature、部署模板及 GitHub Actions | 2026-11-14 近期 Actions 含失败与取消，未有此 SHA 的完整绿色发布门；没有独立证明、最新全套测试结果或实盘收入证据 |

## 固定开发边界

1. **不得开展策略盈利回测，不得恢复合成市场、假定 Queue/Fill、虚拟做市 PnL、Paper 仓位或反事实策略成交。** 只有完整真实账户事件与费用/资金费/退出可用于盈利结论。仅用公开数据不能推断自己的未发生订单是否成交。
2. **保留数学和安全验收。** 使用独立有限状态 Bellman/过滤/财富数值 Oracle 与精确故障时序（Post/Cancel/ACK/部分成交/UNKNOWN/WAL）检查实现正确性；这些非市场数据、不产生收益或盈利结论。
3. **区分实时状态更新与参数估计。** 实时程序每个合法事件/定时器更新 Hawkes 记忆、局部后验、持仓、剩余资源及有界 QVI 候选；未知参数用独立、可溯源的真实观察数据离线校准，经过验收及显式发布。首次完成校准不会自动开放资金。离线工具不可成为做市进程的在线依赖。
4. **禁止把源码检查冒充数学证明。** 数学恒等式、有限参考 Oracle、模型/真实事件识别、误差累计和经济结果分别留证；任何缺口标记 `Unverified` 或 `Unknown`。

## 唯一开放的交付入口

- [#96](https://github.com/highfreqymjz/binance-usdc-mm/issues/96)：完整真实校准联合模型、Release、数学与价值证明。
- [#55](https://github.com/highfreqymjz/binance-usdc-mm/issues/55)：观测合同和真实模型接线。
- [#54](https://github.com/highfreqymjz/binance-usdc-mm/issues/54)：执行、账务、撤单竞态、恢复与独立安全。
- [#56](https://github.com/highfreqymjz/binance-usdc-mm/issues/56)：CI、独立数学与故障验收。
- [#58](https://github.com/highfreqymjz/binance-usdc-mm/issues/58)：真实账户准入、费用、运行与经济证据。
- [#91](https://github.com/highfreqymjz/binance-usdc-mm/issues/91)：文档/代码残留收敛和当前 PR 集成。

历史 PR #93、#100、#102 和 P12 Issue #101 已归档，不是待合并分支或实际获利证据。实际修改须注明最新 main 的 commit SHA，审核/CI/权限与运行证据不能凭本页文字推定完成。

## `main@aac3794` 同步后的本地修复状态

本地清理分支已合并远端 `main@aac3794`。以下修复当前在工作区，尚未提交到 GitHub；本段仅记录代码和本机定向验证，不覆盖上方真实模型与服务器验收缺口。

- 公开只读构建默认无 `live-orders` feature；仅显式构建才包含签名发送实现。Feature-specific 测试也按 transport/offline feature 限定。默认与 `--all-features` 的 connector all-targets 检查均通过，默认检查含未使用的 test-double 警告。
- 模型失效时撤单计划构造或 `Prepare` 失败现在作为错误传播；stale-book 模型故障触发撤单测试通过。没有专门注入“构造撤单计划失败”的故障测试。
- QVI `fixed_times` 拒绝非有限、重复或非严格递减的输入，防止 NaN panic；定向单测通过。
- `ErrorTerm` 分类和类别/来源匹配校验防止把网格测量、哈希声明或零截断项挪用成统计/结构证明。生产风险 Gate 只接收完整 Proven 误差预算；当前没有可用的完整 Proven 联合 Release，因此新增策略风险保持关闭。
- Core 状态版本 13 持久保存会话正 Bellman residual 账本，checkpoint 解码拒绝负数/非有限值。会话累计数学论证及恢复/超限专项测试仍未完成；不可把账本本身当作误差定理。
- 合成 QVI 订单不再作为安全/账务 FSM 测试的前提；`safe_exit` 的生命周期夹具直接准备明确测试命令，模型动作排序由专门的 Decision Gate 测试单独覆盖。

本地已通过：`mm-core --all-targets` 检查；connector 默认与 all-features all-targets 检查；Decision Gate 12 项、Release Error 7 项、fixed-times 1 项、checkpoint pinned schema 1 项、stale-book cancel 1 项、`safe_exit` 72 项（1 项辅助 fixture 被忽略）；`mm-core --lib` 98 项单元测试。`cargo test -p mm-core` 的包级运行在两个数值/模型集成用例均超过 60 秒后手动停止，因此包级全集结果未定；完整 workspace/CI 未运行。`cargo fmt --all -- --check` 与 staged/unstaged `git diff --check` 通过。当前修复仍需经独立 review 和远端 CI；本机通过不等于真实校准 Release、生产端到端或实盘验收。

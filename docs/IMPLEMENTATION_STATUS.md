# 当前实施状态

更新于 2026-11-14，基准是 `integration/p12-exec-2@a4e0696`（已并入 `integration/p12-all`）。下文每条结论都写明证据来源；没写来源的就是没有证据。目标行为见[最终设计](FINAL_SYSTEM_DESIGN.md)，阶段定义见设计 §16.4。

## 一句话现状

系统能从币安实录或实时公开行情一路跑到决策、模拟执行和账务，执行链路在本地替身和东京服务器影子运行中工作；**但还没有证据表明它能赚钱**。在 maker 费为 0 的条件下，目前回放和反事实测过的 6 个 USDC 永续，被动做市全部是负的；真实账户从未连过，真实下单为零。

## 经济结论（最重要）

| 项 | 结论 | 证据 |
|---|---|---|
| 多品种选品筛选（设计 1.4 口径） | maker 费 0 时，BTC/ETH/SOL/XRP/BNB/DOGE 六个 USDC 永续在最优价被动做市均为负：每次被动往返 front 约 −0.35 到 −0.7 bp，back 约 −0.7 到 −1.0 bp；按盘口条件细分的 24 次检验没有任何格子同时满足估计段保守下界 > 0 且留出段验证 > 0。返佣 −1 bp 时 front 全部转正（敏感性，v7 当前要求 maker 恰为 0） | 逆向选择格子（front/back 两界，估计段 04–05/22–23 时，留出段 06/00 时）加 `sim-replay` 的固定价差基线；工具 `tools/pairs-screen`（`integration/p12-pairs` 13ce845、fe52c4d）。这是数据筛选，不是整个系统回放 |
| SOLUSDC 发布包闭环回放（2026-11-13 06 时，1 h） | 发布包 0 挂单 0 成交，净财富 0；相对固定价差挂一手每小时 +0.071 到 +0.135 USDC，靠的是不交易，不是赚钱 | [examples/README.md 的 sim-replay 一节](../examples/README.md)（输入 sha256、命令与区间都在那里） |
| SOLUSDC 发布包终端处置 | 发布包的决策时域只有 6 s，时域终点强制以 taker 平仓（约 3.9 档加 4 bp，约 7e-4 USDC/张，对比价差收益约 1.3e-4），使模型里任何成交都必亏，违反设计 7.1/4.2；22 时留出段（约 2.5 h）的正式策略与“无误差门点估计”诊断策略都 0 挂单。反事实残差另显示成交率被低估约一半（实现 0.49–0.72 对模型 0.29–0.34）、去掉终点平仓后成交后位移约 −0.5 bp（模型用 −3.5 bp）。正在修：拉长时域、终端改为被动退出期望成本、重拟合成交律与逆向选择 | 反事实诊断与残差分解（`integration/p12-simrun-2` dd3d3ec、692e9fd、d9285d0、b05eb7b） |
| 真实净收益、Sharpe、回撤、容量 | 未识别 | 没有真实账户证据 |

结论：当前模型和发布包不能上线赚钱。下一步是修终端处置缺陷、在同一闭环回放里重测，再决定是否值得进入受限真实实验（§16.4 第 6 步）。

## 按 §16.4 阶段

| 阶段 | 现状 | 证据 / 缺口 |
|---|---|---|
| 1 Q0 接口冻结 | 大部分完成：事实、观测、Proposal、发布包 schema 已在代码中固定；协议绑定仍有 `Venue` 分支（Session 等处） | 代码；`ProtocolBinding` 迁移未收尾 |
| 2 Q1/Q2 实现 | 行情→信念→Proposal→模拟执行已闭合：`sim-replay` 把录制经生产 Session 与内核驱动发布包，命令由模拟撮合执行，回报回到内核 | `sim_replay.rs`；examples/README 的回放记录 |
| 3 Q1 真实公开数据 | 东京服务器有币安公开录制（`l2rec-bn`）与影子实例；`evidence-report` 出质量报告 | 服务器录制；完整的数据质量报告未汇总进文档 |
| 4 Q2 拟合与数值验证 | `calibrate-edge-release`、`compare-queue-bounds`（Front/Back 队列界）、`estimate-action-restriction`、`build-release`/`verify-release` 可用；门 ε_A = B_V + B_W、残差账本 D、unidentified 节点已实现 | 代码与单元测试；真实校准包的误差项仍有未知，门因此不新增风险 |
| 5 Q3 执行就绪 | 准备中：私有只读配置（`binance-private-readonly.json`、`mm-readonly@`）、启动账户核验 `account-check`（五项）、运行手册已交付；未连真实账户 | 代码与替身测试；私有只读端到端未跑，真实账户核验未跑 |
| 6–9 | 未开始 | — |

## 执行与运行（已测部分）

| 项 | 结果 | 证据 |
|---|---|---|
| 东京服务器影子延迟（单交易对，公开行情加决策影子，30 min） | 服务延迟报告的端到端分位 P50 4.5 ms、P99 67 ms、P99.9 403 ms；CPU 约 17%；WAL 约 0.75 GB/h | 2026-11 东京 run7 报告（执行线交接记录）。P99 67 ms 经统筹裁决对首版单交易对可接受；P99.9 未达设计 §19.5 的首轮目标 |
| WAL 写入 | 每批一次 fsync；派生记录最迟 1 s；盘口不重复写；tick 只在复核到期写；健康由内核推导 | 代码（设计 §15.4） |
| 进程被杀与恢复 | 15 个 kill 场景全部通过 | `driver_e2e_kill_tests`（本地，release 构建） |
| 本地替身端到端 | exchange-connectors 全量 288 个测试通过（含 e2e），mm-core、mm-sim 全部通过；1.94.0 与 stable 1.99.1 的 workspace clippy 通过 | 本机运行于 a4e0696 |
| 停机撤回未发出报价 | 停机时内核立即撤回 prepared 报价，不再出现 `halt_driver_failure`；有确定性测试 | `a_stop_withdraws_a_prepared_quote_unsent`；相关两个 e2e 串行 8 次全过 |
| 出站白名单 | Binance 只放行 `/fapi/` 与一个 SAPI 只读请求 | `the_egress_allowlist_admits_only_the_api_restrictions_read` |

CI 状态以 GitHub 上对应提交的运行结果为准，本文不代为声明。

## 未解决项

1. 经济：6 个 USDC 永续被动做市均为负；SOLUSDC 发布包 6 s 终端强制 taker 平仓缺陷待修；修后需在同一回放重测。
2. 模型误差：真实校准包仍有未知误差项（执行层隐状态的分解误差不在 Front/Back 队列界内），门因此不新增风险。
3. 真实账户：从未连接。私有只读的端到端、`account-check` 的真实运行、真实对账、费用和 deadman 均未验证。负责人步骤见 [deploy/README.md](../deploy/README.md) 的“私有只读”。
4. 延迟尾部：P99.9 403 ms，没有达到 §19.5 目标；两个 WAL 并行 fsync 已裁决不做。
5. 部署：实盘主服务与独立 watchdog 的安装、接管、升级回滚没有在目标主机演练。
6. 协议绑定：Session 等处仍有内置 `Venue` 分支，`ProtocolBinding` 迁移未收尾。

工程完整、Binance 交易所可用、经济有效三项结论均不标为通过。合成 fixture 和离线参考只作开发输入，不能当真实证据。

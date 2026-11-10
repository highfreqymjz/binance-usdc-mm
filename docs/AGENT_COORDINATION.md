# 新架构协作基线（2026-11-10）

当前同步分支：`coord/architecture-baseline-20261110`，基于远端 `main` 的 `685def6`。本次迁移保存工作目录现有代码，不代表所有能力已验收。基线 PR 合并前，agent 必须从其最新远端 SHA 创建独立分支；合并后从最新 main 开始。不要混用旧分支。

## 生产架构

`exchange-connectors` 是统一交易所入口；`trading-types` 提供共享精确类型；`mm-core` 负责模型、风控、账务、单写者状态和持久化；`binance-protocol` 是协议适配。`tests/legacy-regression` 仅用于回归验证，不得进入生产依赖。Kraken 和 Binance 必须使用相同核心合同，交易所差异留在适配层。

## 认领与汇报

先查看 [新架构总控 #51](https://github.com/highfreqymjz/binance-usdc-mm/issues/51) 及其子任务 #52–#56。认领评论包含：agent 标识、任务号、基准 SHA、分支名、worktree 绝对路径、精确文件清单、接口依赖和计划验收。没有评论不算认领。一个文件只能有一个实现 owner；跨任务改动先由统筹协调。

每次汇报提供：完成行为、commit/PR、执行命令与结果、未解决项、下一依赖。状态使用：未开始、认领中、实现中、待审核、已合并、实测待验收、验收通过。禁止把“代码存在”写成“端到端可运行”。

PR 必须指向任务，包含能复现原缺陷的测试和非作者审核。验收需要 fmt、workspace all-target clippy、workspace tests、文档和 CLI smoke；MSRV 及依赖审计按 CI 执行。真实账户及下单需要另行明确授权。

## 基线已知限制

- 观测桥尚需核实生产接线和订单簿、序列、覆盖域、reference/official mark 语义。
- 自动恢复、预算、fencing 和独立 watchdog 需要故障及进程级验收。
- 上次本地检查 clippy 通过，workspace tests 231 通过（过滤了 loopback TLS/WebSocket 测试，另有既有 ignored）；fmt 在 observation_bridge 失败。这是历史检查结果，当前 PR 必须重新给出证据。
- 新架构 lockfile 与旧 main 的 Dependabot 更新不完全一致，需要专门审核依赖与 advisory，不可假定安全更新已经全部继承。
- Kraken 曾通过公开行情 smoke；Binance 测试环境受到 HTTP 451 限制。不能据此声称两个交易所的私有执行都已实测。
- 旧 issue 关闭仅表示任务入口被替代，不表示其所有需求完成。历史需求必须逐条映射为当前已实现证据、后续任务或明确暂缓原因。

旧架构的归档、历史 worktree 和任务入口按用户要求清理，不作为后续开发依据。Git 提交历史不重写。

## 本轮最终架构验收

核心层不依赖具体交易所。连接、订阅、能力声明、认证、规则/单位、账户、订单命令、查询/恢复、预算和健康状态必须有明确公共合同。Kraken 与 Binance 都通过相同抽象接入；新增第三个合成适配器应无需修改策略、风控、账务及连接调度分支。交易所不支持的能力必须通过 capability 显式拒绝。不得以生产核心中的 venue 分支冒充适配器抽象。真实连接验证分别报告公共与私有、测试与生产环境，以及受地区限制的阻塞。

# 新架构协作基线（2026-11-10）

当前同步分支：`coord/architecture-baseline-20261110`，基于远端 `main` 的 `685def6`。本次迁移保存工作目录现有代码，不代表所有能力已验收。基线 PR 合并前，agent 必须从其最新远端 SHA 创建独立分支；合并后从最新 main 开始。不要混用旧分支。

## 生产架构

`exchange-connectors` 是统一交易所入口；`trading-types` 提供共享精确类型；`mm-core` 负责模型、风控、账务、单写者状态和持久化；`binance-protocol` 是协议适配。`tests/legacy-regression` 仅用于回归验证，不得进入生产依赖。Kraken 和 Binance 必须使用相同核心合同，交易所差异留在适配层。

## 认领与汇报

先查看 [新架构总控 #51](https://github.com/highfreqymjz/binance-usdc-mm/issues/51) 及其子任务 #52–#58。认领评论包含：agent 标识、任务号、基准 SHA、分支名、worktree 绝对路径、精确文件清单、接口依赖和计划验收。没有评论不算认领。一个文件只能有一个实现 owner；跨任务改动先由统筹协调。

每次汇报提供：完成行为、commit/PR、执行命令与结果、未解决项、下一依赖。状态使用：未开始、认领中、实现中、待审核、已合并、实测待验收、验收通过。禁止把“代码存在”写成“端到端可运行”。

PR 必须指向任务，包含能复现原缺陷的测试和非作者审核。验收需要 fmt、workspace all-target clippy、workspace tests、文档和 CLI smoke；MSRV 及依赖审计按 CI 执行。真实账户及下单需要另行明确授权。

## 基线已知限制

- 观测桥尚需核实生产接线和订单簿、序列、覆盖域、reference/official mark 语义。
- 自动恢复、预算、fencing 和独立 watchdog 需要故障及进程级验收。
- 上次本地检查 clippy 通过，workspace tests 231 通过（过滤了 loopback TLS/WebSocket 测试，另有既有 ignored）；fmt 在 observation_bridge 失败。这是历史检查结果，当前 PR 必须重新给出证据。
- 新架构 lockfile 与旧 main 的 Dependabot 更新不完全一致，需要专门审核依赖与 advisory，不可假定安全更新已经全部继承。
- Kraken 曾通过公开行情 smoke；Binance 测试环境受到 HTTP 451 限制。不能据此声称两个交易所的私有执行都已实测。
- 旧 issue 关闭仅表示任务入口被替代，不表示其所有需求完成。历史需求必须逐条映射为当前已实现证据、后续任务或明确暂缓原因。

2026-11-10: Explicit user approval received. Removed 4 obsolete worktrees, 13 local branches and 14 remote branches, including unmerged work. Only main and coord/architecture-baseline-20261110 remain locally and remotely. Old archive and superseded task/PR entries were already removed/closed. Commit history was not rewritten.

## 本轮最终架构验收

核心层不依赖具体交易所。连接、订阅、能力声明、认证、规则/单位、账户、订单命令、查询/恢复、预算和健康状态必须有明确公共合同。Kraken 与 Binance 都通过相同抽象接入；新增第三个合成适配器应无需修改策略、风控、账务及连接调度分支。交易所不支持的能力必须通过 capability 显式拒绝。不得以生产核心中的 venue 分支冒充适配器抽象。真实连接验证分别报告公共与私有、测试与生产环境，以及受地区限制的阻塞。

## 统筹控制台

唯一目标规范是 FINAL_SYSTEM_DESIGN；本文件是本地工作入口，GitHub #51 是协作认领入口。统筹负责主线排序、接口冻结、文件争议、验收状态及集成；实现由其他 agent 认领。当前没有任何任务被默认视为已接单。

| 任务 | 工作与文件归属摘要 | 前置 | 状态 / owner |
|---|---|---|---|
| [A #52](https://github.com/highfreqymjz/binance-usdc-mm/issues/52) | 公共连接/能力/事实/命令合同、注册与第三适配器；trading-types、新 facade、lib 导出 | 无 | 未开始 / 待认领 |
| [B #53](https://github.com/highfreqymjz/binance-usdc-mm/issues/53) | 双所协议/认证/规则/查询/执行/历史，独立 venue 模块 | A 接口冻结 | 未开始 / 待认领 |
| [C #54](https://github.com/highfreqymjz/binance-usdc-mm/issues/54) | daemon/driver/session/stream/broker、恢复/预算/保护/控制；不占用模型文件 | A、B、D、F 接口 | 未开始 / 待认领 |
| [D #55](https://github.com/highfreqymjz/binance-usdc-mm/issues/55) | observation_bridge 与独立测试，canonical 状态/时钟/schema | A/F schema 协调 | 未开始 / 待认领 |
| [E #56](https://github.com/highfreqymjz/binance-usdc-mm/issues/56) | 独立 conformance/故障测试、CI、依赖、示例与状态文档 | 全程参与 | 未开始 / 待认领 |
| [F #57](https://github.com/highfreqymjz/binance-usdc-mm/issues/57) | mm-core/joint 和 engine 模型决策路径，缓存身份、离线发布和有限候选 | A/D 合同协调 | 未开始 / 待认领 |
| [G #58](https://github.com/highfreqymjz/binance-usdc-mm/issues/58) | 发布/运维包和按需离线经济工具，与 E 先分文件 | A–F 可验证交付 | 未开始 / 待认领 |

### 主线与发布门

1. 先 A 确定适配器边界；F 修复缓存/制品/控制 P0；D 修复观测合同。这三者先发布接口草案，避免其他 agent 猜接口。
2. B 实现两所同合同，C 完成真实调用和有界调度。禁止用示例或手工 control 输入代替自动生产路径。
3. E 独立复核第三适配器、双所与进程级故障，G 补齐完整运行交付。未解决 P0 保持 draft。
4. 统筹核对设计16.2逐项证据，协调非作者审核和必需检查，再集成。各所真实公共/私有和经济证据分别结项；没有账户授权则保持实测待验收。

### 杂项与覆盖清单（不得静默遗漏）

- E：格式、锁定依赖、安全更新、MSRV、完整 loopback 测试、文档构建、release/CLI smoke、缺失示例、失效链接及旧入口扫描。
- C：真实 receive/apply/send 时钟分离、持续输入调度公平、异步恢复、token refill、保护额度、网络 deadline、续期、停机撤单/残仓与 watchdog 接管。
- D/F：所有审查 D1–D7 逐项挂反例和证据；支持域/误差未知不得填零，生产不启动训练、整网格求解或统计晋级服务。
- B/G：真实 fees 来源与有效期、funding、活动订单/分页保留、账户模式/乘数/保证金能力、配置和密钥权限。
- G：日志轮转/保留/磁盘边界、发布 manifest、升级/回滚、故障 runbook、账户财富离线核算、尾损/容量及实验授权记录。
- E：旧任务的有效需求按最终设计逐条对照，原“晋级/在线治理/多策略”内容依现设计收敛，不能重新引入生产；需求明确不做时记录设计依据。

### 每次统筹更新要求

同步任务状态、认领者与工作树、当前 base/PR SHA、阻塞接口、检查结果、下一项可执行工作。冲突先停重叠文件再裁定归属；不替其他 agent 声称完成。设计改动须先由统筹整合进最终设计，再调整任务验收。

### 当前集成记录

- 新架构基线 PR：[#59](https://github.com/highfreqymjz/binance-usdc-mm/pull/59)，draft，尚未合入 main；agent 从该分支最新远端 SHA 开始。
- 共享目录发现其他 agent 持续修改 connectors.rs 测试；这些实现改动不随统筹文档提交，需作者关联任务并转入独立 worktree。
- Cleanup completed after explicit user approval; the earlier approval block is resolved. Other agents' uncommitted connectors.rs tests remain in the active worktree and are excluded from this coordination commit.

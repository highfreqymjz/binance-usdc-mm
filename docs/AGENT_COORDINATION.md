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

2026-11-10 用户明确批准后，已删除4个旧 worktree、13个旧本地分支和14个旧远端分支（含未合并内容）；本地/远端仅保留 main 与 coord/architecture-baseline-20261110。旧归档和旧任务入口已清理，提交历史未重写。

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
- 清理已完成，先前审批阻塞已解除。其他 agent 在当前目录未提交的 connectors.rs 测试保留，不随统筹文档提交。

## 文档维护与接口冻结（2026-11-10 全面审查）

最终设计新增15.6–15.8（调度/时间/背压、启动/控制权限/退出、发布与升级）和17.1–17.5（依赖、模块归属、公共接口、数据schema、验收追溯）。各任务必须覆盖这些合同，不能只完成最初issue标题中的部分。

| 主线接口/交付 | 冻结责任与先后 | 结项证据 |
|---|---|---|
| adapter/registry、能力/类型化错误/请求及结果 DTO | A 起草，B/C审核；A 独占 lib/公共类型；依赖变更先与E排期 | 接口草案及SHA、第三adapter conformance |
| raw/canonical/已提交Frame、时钟、schema、支持域 | A/D/F共同确认，D实现映射，C生产接线；engine具体区段先认领 | 多事件/来源/时钟/失败反例、端到端数据链 |
| 异步恢复/网络工作/结果提交、预算及fencing | C 起草，B提供wire与完整性合同，E审核故障；禁止同步REST阻塞写者 | 持续输入/慢I/O/丢结果/旧owner故障证据 |
| 模型发布、缓存、Proposal和有限动作 | F起草，D/C确认输入/期限/状态；engine模型区段F独占 | 语义hash、冷/热/禁用缓存和WAL一致 |
| 配置/manifest/checkpoint兼容、控制面/停机 | C/F给schema及权限，E验证示例，G完成运行/升级/回滚手册 | 版本兼容矩阵、clean/unclean与恢复演练 |
| 使用及状态文档 | E负责README/连接指南/实施状态；G负责发布与运维；最终设计/本文件由统筹整合 | 无失效命令/旧入口，设计→实现→测试逐条可追溯 |

杂项补充：移除无效control示例引用；不再把公共-only配置写作watchdog可启动配置；最终交付仍须提供经过验证的执行/应急配置模板。旧独立集成报告与验证日志中重复的旧状态/任务/接口手册已移除；保留的历史记录不构成当前开发指令。当前审查结论见 [DOCUMENTATION_AUDIT.md](DOCUMENTATION_AUDIT.md)。


## 冻结框架后的实施排程（2026-11-10）

以最终设计16.3–16.7为完整流水线和验收来源。模型框架冻结；只补全计算、校准、修错和优化。以下是实施排程，不表示任务已被认领。本轮 `model_completeness` 与 `pipeline_review` 两个只读审查 agent 已提交审查意见，没有修改实现或认领 A–G。

| 波次 | 安排 | 交接结果与启动条件 |
|---|---|---|
| 0 | 统筹＋A/D/F，E 独立审查 | 冻结共同 schema、单位、时钟、状态所有者、最小端到端样例；无互相等待的接口 |
| 1 | A 基础抽象；D 观测桥；F 缓存/身份/完整计算；E 先固定反例 | 独立 worktree 和文件 owner；每项以原缺陷转绿和调用链证据交接 |
| 2 | B 双所适配；C 模拟垂直链路与有界调度；D/B 真实公开采集 | 最小接口冻结即启动，不等完整模型；公开采集不等私有或资金授权 |
| 3 | F 离线拟合与继续价值；C 恢复/保护；G 数据与运维交付；E 集成故障测试 | 真实数据质量报告、发布包、压力/性能/重放证据 |
| 4 | B/C 授权私有只读与受限执行；F/G 分析；E 独立复核 | 实际费用/执行支持；实验预算单列；未证明盈利不阻塞获准识别实验 |
| 5 | 统筹发布裁决，C/G 部署，E 验证回滚 | 小范围单版本生产；工程、真实可用、经济有效分别签证据 |
| 后续 | F/G 按需离线改进，E 复验，统筹安排发布 | 固定框架内问题→数据→修订→时间外验证→受控发布；资金范围不自动扩大 |

实施 agent 每次交付必须列出：设计条款、输入/输出接口版本、精确文件、base/commit/PR、复现与验收命令、数据 manifest、未解决风险、下游可用接口。上游不能以“已有函数”代替真实调用；下游不能以 mock 通过替代真实协议验收。

共享接口变动先交统筹协调；E 对每个关键实现安排非作者审核，不能由作者自签关闭。四个并发槽位下按就绪依赖滚动安排，不为同时启动七个角色制造文件冲突。真实资金发布需账户/动作/资本/损失/退出权限明确；本轮规划本身不启动订单。

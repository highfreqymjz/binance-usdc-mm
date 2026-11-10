# 当前实施状态

更新：2026-11-10。唯一目标规范是 [FINAL_SYSTEM_DESIGN.md](FINAL_SYSTEM_DESIGN.md)；工作归属及依赖见 [AGENT_COORDINATION.md](AGENT_COORDINATION.md)，GitHub 总控 [#51](https://github.com/highfreqymjz/binance-usdc-mm/issues/51)。本文描述当前源码，不把设计目标写成已经实现。

## 当前结构与已存在代码

- `exchange-connectors` 是统一应用，具有 query/capture/replay/model/serve/control/watchdog；Kraken/Binance 认证、公共/私有协议及执行适配均有代码。
- `trading-types` 负责精确类型/基础规则，`mm-core` 负责事实、联合模型、控制、风险、账务、订单、WAL、预算和 fencing；`binance-protocol` 是 wire 边界。旧生产二进制已删除，历史测试隔离在 `tests/legacy-regression`，不是生产运行时。
- 有单写者证据服务、可选 driver、共享网络预算门、保守 bootstrap、分阶段自动恢复和独立 watchdog takeover。代码存在，完整故障和真实账户验收尚未完成。
- 模型作业包括观测尺度拟合/评分、离线编译/验证、有限数学参考及经济诊断；共享局部联合过程、后验、合法动作和账务已有实现。目标生产只使用固定发布参数、增量信念和有限动作比较。
- 当前 `Venue` 是 Kraken/Binance 枚举，多个 adapter 模块直接按 venue 分支。尚不能据此宣称公共可扩展连接接口和第三个 adapter 路径已完成；由 #52/#53 收敛。

## 当前阻断项与归属

| 范围 | 仍需完成/核实 | 任务 |
|---|---|---|
| 可扩展抽象 | 公共生命周期/流/命令/查询/能力/预算/错误合同，生产 registry，第三合成 adapter 无需改核心 | A #52 |
| 双所适配 | 官方逐端点 manifest、规则/签名/单位/成本/错误向量，当前活动订单与完整历史、两个 adapter conformance | B #53 |
| 生产调度与恢复 | 队列持续非空时 driver 饥饿、恢复同步 I/O、receive/apply 时钟、真实观测到决策/发送、预算/fencing/重启/接管/停机残仓 | C #54 |
| 观测桥 | 多档 BBO、完整 coverage、全部事件映射、mark/reference 分离、schema/support、原子性、序列/来源；尚未生产接线 | D #55 |
| 独立验收与清理 | 工程/故障矩阵、MSRV、完整 loopback、advisory/lockfile、可用示例和接口/依赖边界 | E #56 |
| 模型控制 | 缓存 key 的 mode/连续状态、运行缓存污染制品 hash、冷热路径检查差异；离线发布、有限候选、路径/误差证书 | F #57 |
| 完整发布 | 可用执行/应急配置、权限/日志/升级/回滚/故障手册、精确账户经济/容量离线工具 | G #58 |

详细源码证据和缓存反例见 [DESIGN_REVIEW_20261110.md](DESIGN_REVIEW_20261110.md)。发现问题不代表本次文档修订已修复生产代码。#52–#58 的当前认领以 GitHub 评论及管理文档为准，未认领不能视为正在实现。

## 已有验证的边界

- 既有检查记录：严格 all-target clippy 通过；过滤 loopback TLS/WebSocket 后 workspace tests 231通过、0失败、1既有 ignored、1明确过滤。fmt 曾在 observation_bridge 失败；不是全部检查通过。
- 独立缓存探针3个断言失败，证实缓存状态/语义身份问题。探针保留于审查记录，不混入既有测试通过数。
- 公开 Kraken 查询/采集和 service 启动/恢复曾通过；Binance demo 曾被 HTTP451 阻挡。私有账户、真实订单和独立进程恢复未取得完整验收证据。
- 本次文档审查不重新认证整个代码工作树。其他 agent 未提交的测试不能计为当前分支已验收能力。每个实现 PR 必须提交最新完整检查结果。
- 声明 MSRV1.94；此前本机仅 stable1.98，MSRV 不冒称已在本地验证。依赖锁与旧 main 安全更新存在差异，由 #56 重核。

## 集成与完成口径

新架构在 [draft PR #59](https://github.com/highfreqymjz/binance-usdc-mm/pull/59)，尚未合入 main。旧任务/PR 已关闭，旧分支/worktree 已按用户明确授权清理；不是恢复这些旧入口继续开发。文档审查及任务安排由统筹负责，实现由其他 agent 认领。

完整项目按设计16.2逐项结项：工程完整、各交易所真实环境可用、经济有效分别报告。真实费率/延迟/费用后优势/容量/尾损属于实测待验收；没有资金授权不执行真实订单，也不填造收益数字。

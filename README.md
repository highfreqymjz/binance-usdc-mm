# Binance USDⓈ-M 线性永续做市系统

本项目在单实例、单交易对上运行 Binance USDⓈ-M 做市，经营目标为真实净利润。发布、服务与只读查询入口见[部署说明](deploy/README.md)。

Trader 是唯一的权威事实、账本和发送写者。Trader 在事件线程消费 Core 已应用的事件及相邻状态，后台求解线程基于不可变切面计算模型和控制快照，由 Core 验证并记账安装。学习检查点绑定 Core WAL 水位。Real 发送受独立 Watchdog、发送围栏和实际授权约束。

## 从哪里恢复项目状态

新会话先看[仓库协作规则](AGENTS.md)，再看[实现状态](docs/IMPLEMENTATION_STATUS.md)顶部的当前工作摘要。状态页列出当前唯一实现工作、冻结/待决研究结论、Issue 和最小下一步。按该工作链接读取必要合同和验收项，无需从头加载全部历史记录。

| 需要确认的事实 | 权威文件 |
|---|---|
| 生产数学、系统边界、决策与发送合同 | [最终设计](docs/FINAL_SYSTEM_DESIGN.md) |
| 当前代码状态、运行证据、阻塞与研究队列 | [实现状态](docs/IMPLEMENTATION_STATUS.md) |
| 哪些证据足以验收或放行 | [数学与生产验收](docs/MATHEMATICAL_ACCEPTANCE.md) |
| 研究推导、反例、实验及研究决策 | [研究记录](docs/research/) |
| 参数和证据来源 | [配置与证据来源](docs/CONFIG_AND_EVIDENCE_TRUTH.md)、[参数来源](docs/PARAMETER_PROVENANCE.md) |
| 迁移顺序、运行、保护和恢复 | [迁移清单](docs/CLEANUP_AND_MIGRATION.md)、[操作手册](docs/OPERATIONS.md)、[部署说明](deploy/README.md) |

研究记录不是生产合同。只有被批准且已进入最终设计的决策才能改变生产语义。实现状态记录源码事实和已取得证据，历史运行记录只适用于其明确的版本、市场和账户，不自动证明当前系统通过。未实测项目保持 `NotVerified`。

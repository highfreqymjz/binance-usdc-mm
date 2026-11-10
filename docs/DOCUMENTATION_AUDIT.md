# 全量文档一致性审查

审查日期：2026-11-10，America/New_York。对象为当前工作树全部 Markdown、合成说明文件、CLI参数、服务/driver配置类型、workspace边界及任务入口。本次只修改文档与工作安排，不实现生产代码，不重新认证并行agent的未提交测试。

## 结论与边界

现行目标已统一到最终设计：一个交易所无关抽象、Kraken/Binance两个必需实现、第三合成适配器扩展证明、共享事实/模型/风险/账务/执行、单写者生产运行、离线模型构建与经济验收、完整发布运维。工程完整、真实交易所可用、经济有效分别结项。

文档已覆盖模块级代码职责、依赖方向、接口输入输出及失败语义、数据/时钟/持久化/资源/权限合同和验收追溯。**具体公共trait签名、DTO/schema、官方端点/错误/成本manifest、checkpoint兼容矩阵和部署容量数值尚须在A–G实现任务中冻结并验证**。它们已列为必需交付，不代表代码现在已经完成，也不能称“所有API合同已冻结”。

## 文件职责与本轮处理

| 文档 | 唯一职责 | 清理/补齐 |
|---|---|---|
| [README](../README.md) | 当前入口与阅读导航 | 删除不存在的control输入文件引用，移除不满足执行条件的watchdog示例；纠正恢复/保护未实现的旧说法 |
| [CONTRIBUTING](../CONTRIBUTING.md) | 开发检查与提交规则 | 改为2.1–2.3和15–17合同；纠正没有实盘入口的模糊表述 |
| [AGENTS](../AGENTS.md) | agent开始工作约束 | 统一到设计/管理入口，独立worktree、先认领和文件归属 |
| [最终设计](FINAL_SYSTEM_DESIGN.md) | 唯一目标架构/数学/代码合同 | 补调度/时间/背压、权限/停机、发布/兼容及模块/接口/数据/验收映射；保留计算完整性和Q0–Q4执行流水线 |
| [管理文档](AGENT_COORDINATION.md) | 主线、任务、owner、接口冻结和杂项 | 七项工作及共享文件责任；同步实际Git清理状态和本次文档维护要求 |
| [协作流程](COLLABORATION.md) | 认领、审核、合并和证据要求 | 移除旧固定agent称谓；基线未合并时从指定SHA开始，不误从旧main实现 |
| [连接指南](EXCHANGE_CONNECTIONS.md) | 当前CLI/配置和边界 | 删除多轮增量覆盖式叙述；补bootstrap/recovery/emergency_only、control/watchdog真实前置与未验收项 |
| [实施状态](IMPLEMENTATION_STATUS.md) | 当前源码能力/缺口 | 删除重复历史状态和“代码无恢复/watchdog”矛盾；列可扩展抽象尚未完成、关键P0和各任务 |
| [执行验收](EXECUTION_SAFETY_ACCEPTANCE.md) | 当前生产故障矩阵 | 移除旧DurableEngine作为生产接口的表述；补双所/第三adapter、异步调度、恢复/存储/保护/停机矩阵 |
| [源码审查](DESIGN_REVIEW_20261110.md) | 带日期的缺陷与反例证据 | 移除瞬时未合并Git状态，明确由任务跟踪，保留真实失败探针 |
| [验证日志](VALIDATION_LOG.md) | 带日期的执行证据 | 删除嵌套旧实施状态/模型手册/旧任务清单，改正“Q4已完成”暗示；历史命令/路径仅为当次记录 |
| `examples/model-scenario.txt` | 合成反例的说明 | 明确旧命令/fixture已移除；无现行运行指令，非市场数据 |

旧独立集成报告 `INTEGRATION_REVIEW_20261108.md` 已删除，其验证摘要已在验证日志保留。没有另建替代架构。历史测试/审查中的旧名称仅用于辨认当次证据，不能作为继续开发或部署入口。

## 需求覆盖与验收归属

| 必需范围 | 最终设计 | 实现/独立验收 |
|---|---|---|
| 抽象/能力/注册/错误/第三adapter | 2.1–2.3、17.1–17.4 | A/B，E验收 |
| 精确单位、canonical事实、观测/时间与支持域 | 3、5–6、15.6、17.3–17.4 | B/D/F/C，E验收 |
| 财富/执行/队列/动作条件核及固定发布控制 | 4–8、12–13、16.3 | F，B/C/D对接，E验收 |
| 网络与预算、单写者/并发、UNKNOWN及账务 | 13、15.1–15.6 | B/C，E验收 |
| 恢复、deadman、fencing、独立应急及退出 | 4.2、15.3、15.7–15.8 | C/B/G，E验收 |
| 数据/拟合/参考验证/经济/尾部与容量 | 9–14、16.4–16.6 | D/F/G，E验收 |
| 配置、密钥/传输、日志/归档、发布/升级/回滚 | 15.4、15.7–15.8、16.2、17.4 | B/C/G，E验收 |
| 完整工程检查、独立审核和关闭证据 | 16–17、执行验收清单 | E，统筹控制集成 |

## 本轮验证

- 12份现行Markdown检查通过：本地链接与所引example文件无缺失，代码块成对，无冲突标记；最终设计18个主章节连续、67个编号子章节无重复。两份service示例核对为公共-only、交易能力全false、绑定/core合同一致。CLI及driver字段已对照源码。
- `git diff --check`；三个合成数学/情景脚本：`verify_architecture_decisions.py`、`verify_qvi_contract_examples.py`、`evaluate_design_scenarios.py`。这些只能验证声明的合成算术，不能证明模型/实盘完成。
- 复核官方 [Kraken限流](https://docs.kraken.com/exchange/guides/futures/ratelimits)、[已弃用费用接口说明](https://docs.kraken.com/api-reference/fee-schedules/get-fee-schedules)、[Futures WS](https://docs.kraken.com/exchange/guides/futures/websockets) 及 [Binance General Info](https://developers.binance.com/en/docs/products/derivatives-trading-usds-futures/general-info)。不将此小范围核对称为逐端点官方API全面认证；完整manifest由B/E交付。
- 未运行或声称新一轮全量Rust检查、未访问真实账户、未下单。当前工程阻断项仍在实施状态中。

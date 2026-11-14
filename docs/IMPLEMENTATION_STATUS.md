# 当前实施状态

源码复核基准为 2026-11-13 的 `main@77e1d843ef84e5f296a37eae53722a1bb555a0cf` 及当时的工作树。本次覆盖静态源码与文档核对，未运行构建、测试、仿真或账户实验。

## 源码能力与缺口

| 范围 | 已有源码 | 仍缺的完成条件 |
|---|---|---|
| 规范化和事实 | Binance 解码、Session、canonical Book、精确单位 | Binance 当前实录质量、覆盖与因果时间报告 |
| 账户费率准入 | 配置费率与账户实际费率比较及有效期检查 | 已强制核验实际 maker 恰为零（正/负费率均阻止新增风险） |
| 账务和执行 | 单写者 Engine、订单 FSM、精确残差、WAL、预算、fencing | 完整独立故障验收、真实账户对账和执行证据 |
| 观测和后验 | 内容 schema、特征条件化、无消息传播、观测训练评分 | 私有决策流、apply 时间和 timer tick 在离线数据中的完整一致性 |
| 继续价值和决策 | QR-Hawkes、联合过滤、QVI、固定制品、有限动作、误差未知阻断 | QVI 时间网格上限已按生成量计数；严格误差与动作/路径风险证据、真实校准发布包 |
| 离线拟合 | `training_export`、`release_calibration::calibrate_with`、`fit_program` | 带冻结 Plan 和数据身份的真实 Dataset→Program→Release 交付 |
| 恢复和保护 | 活动单/历史对账、deadman、独立 watchdog、停机状态 | 目标 Binance 账户及 Linux 主机上的故障、接管和退出演练 |
| 模型诊断 | 观测评分、markout 与配对回放工具 | 实时只读跟随、实录与模拟共用诊断入口，以及逐事件定位模型偏差的完整报告尚待串联 |
| 仿真 | 真实模拟撮合、自有订单、三种基线、参考策略和精确财富 | `Engine::decide_continuous` 已接入 mm-sim 作为 `Strategy::Production`（当前返回空意图，不执行交易）；两个数据源与生产策略统一端到端入口 |
| 部署 | 公开只读 shadow/census 脚本和 systemd 单元 | Binance 实盘主服务、watchdog、冻结配置及升级回滚的完整交付 |
| 经济和容量 | 离线账户经济计算、配对回放、markout 工具 | 连续账户封口、实际费用/funding/退出、时间外比较、尾损和目标主机容量 |
| 币安 adapter | registry、能力合同、ProtocolBinding 和共同合同测试源码 | Binding/Venue 已统一；生产只注册 Binance，默认 registry 不再注册 Kraken |

## 阶段判断

Q0：合同已定义，通用绑定迁移未收尾。Q1/Q2：主要模型和控制代码存在，真实数据、发布与证书未完整闭合。Q3：执行恢复主体存在，实网验收未完成。Q4：经济与容量证据未完成。

工程完整、Binance 交易所可用、经济有效三个结论均不标为通过。最终完成条件见 [最终设计 §16.3–16.4](FINAL_SYSTEM_DESIGN.md)。合成 fixtures 和离线参考保留为开发输入，不能提升为真实证据。

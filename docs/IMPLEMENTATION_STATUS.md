# 当前实施状态

更新：2026-11-13（America/New_York）。源码复核基准：GitHub `main` / `77e1d843ef84e5f296a37eae53722a1bb555a0cf`；后续清理改动见当前分支 diff。本轮按用户要求只读代码、整理文件，不运行测试，不继承“工程门全部绿色”或“P0–P2 全部完成”的声明。

## 源码能力与缺口

| 范围 | 已有源码 | 仍缺的完成条件 |
|---|---|---|
| 规范化和事实 | Binance/Kraken 解码、Session、canonical Book、精确单位 | Binance 当前实录质量、覆盖与因果时间报告 |
| 账务和执行 | 单写者 Engine、订单 FSM、精确残差、WAL、预算、fencing | 完整独立故障验收、真实账户对账和执行证据 |
| 观测和后验 | 内容 schema、特征条件化、无消息传播、观测训练评分 | 私有决策流、apply 时间和 timer tick 在离线数据中的完整一致性 |
| 继续价值和决策 | QR-Hawkes、联合过滤、QVI、固定制品、有限动作、误差未知阻断 | 数值资源上限复核、严格误差与动作/路径风险证据、真实校准发布包 |
| 离线拟合 | `training_export`、`release_calibration::calibrate_with`、`fit_program` | 带冻结 Plan 和数据身份的真实 Dataset→Program→Release 交付；已删除的空模型适配器不能充当这条链 |
| 恢复和保护 | 活动单/历史对账、deadman、独立 watchdog、停机状态 | 目标 Binance 账户及 Linux 主机上的故障、接管和退出演练 |
| 仿真 | 真实模拟撮合、自有订单、三种基线、参考策略和精确财富 | `Engine::decide_continuous` 尚未接入 mm-sim；`production_policy_evaluated` 仍为 false |
| 部署 | 公开只读 shadow/census 脚本和 systemd 单元 | Binance 实盘主服务、watchdog、冻结配置及升级回滚的完整交付 |
| 经济和容量 | 离线账户经济计算、配对回放、markout 工具 | 连续账户封口、实际费用/funding/退出、时间外比较、尾损和目标主机容量 |
| 适配扩展 | registry、能力合同、ProtocolBinding 和共同合同测试源码 | 配置/Session/Driver 仍使用旧 Binding/Venue，第三适配器未贯穿完整生产路径 |

## 阶段判断

Q0：合同已定义，通用绑定迁移未收尾。Q1/Q2：主要模型和控制代码存在，真实数据、发布与证书未完整闭合。Q3：执行恢复主体存在，实网验收未完成。Q4：经济与容量证据未完成。

工程完整、Binance 交易所可用、经济有效三个结论均不标为通过。最终完成条件见 [最终设计 §16.3–16.4](FINAL_SYSTEM_DESIGN.md)。合成 fixtures 和离线参考保留为开发输入，不能提升为真实证据。

## 本轮清理

移除过期独立审查/研究文档和重复任务表；修正 README 冲突标记与仿真旧说明；删除无调用、生成无效模型的 `dataset_to_training_request` 及无调用的旧 adaptive 粒子过滤包装；移除仿真 CLI 固定打印的历史测量数字。共享模型算子、必要参考计算、历史格式解码和 checkpoint 拒绝测试保留。

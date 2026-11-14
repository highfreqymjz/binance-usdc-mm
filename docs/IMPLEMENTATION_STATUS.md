# 当前实施状态

本页对照 [最终设计](FINAL_SYSTEM_DESIGN.md) 记录源码现状。仓库处于清理和整合过程中；源码路径、编译检查、真实数据证据和账户/主机验收分开记录，不把代码存在或合成样例写成实盘验收。

## 源码能力与缺口

| 范围 | 源码中可确认的能力 | 尚未满足的完成条件 |
|---|---|---|
| Binance adapter | Binance public/private wire 解析、REST/WS、registry、能力合同、规范化事实和单写者执行门；生产配置统一使用 `execution::Binding`，不存在平行 `ProtocolBinding` facade | Session、Driver、MarketAdapter 等仍有 venue 条件分支，需逐条核对扩展边界；目标账户及主机上的恢复/停机证据未提供 |
| 单一账本与执行 | Engine、订单状态、账务、WAL、预算、fencing、恢复状态和风险门 | 需逐条核对 §15 的 admission、重启和故障语义与真实调用路径；目标账户及主机上的恢复/停机证据未提供 |
| 市场输入与规范化 | Binance 录制读取、协议解码、canonical Book、精确单位、序列/快照处理；旧非 Binance 录制/回放分支及归档样本耦合测试已删除 | 录制数据上的真实连续性、时钟和主机容量证据尚未提交 |
| 模型与离线求解 | 主程序 `calibrate-release` 是唯一拟合编排入口：通用 Plan 拟合扩散、Hawkes、延迟和观测目标；quote-edge TemplateInput 保留 OU edge/MarkPrice/markout 专用拟合，但共用校准入口、切分与发布输入，均输出 `ReleaseBuild` 和对应 hash 报告；主程序 `build-release` 唯一生成 `ModelRelease`，`verify-release` 校验/重建；有限 Bayesian/SMDP 结果标为 `reference_only` | 个别计划未声明或无数据的参数仍保留输入值并在报告列明；需补联合转移/队列/执行核的真实识别、继续价值误差证据、时间外验证及目标数据发布证据 |
| 模型诊断 | 观测投影、内容批次、训练导出、预测/结果评分；录制和 QR-Hawkes/adversarial 生成帧进入同一 Binance `sim_replay` Session/Engine 决策入口 | 实时只读消费和逐事件定位报告尚未闭合；市场 gap 会持久写入 `ModelUnavailable`，能否重暖取决于 release 的 recovery contract；生成模型仍需独立校准证据 |
| 模拟 | `sim-replay` 按生产 Session→Engine→持久 `take_command` 准入处理 Post/Cancel/Amend/Reduce；`mm-sim::recorded` 负责录制行情下的虚拟延迟与队列界，复用 `mm-sim::accounting::Account`/`mm-core::Ledger` 记账，并将成交费残差、成交与 Receipt 作为 canonical 私有事实回写。录制输入 `sim-replay` 与 QR-Hawkes/adversarial 生成输入 `sim-generate` 共用该入口。`mm-sim::venue` 拥有生成市场的内部 L3 真值撮合和基线/反事实实验；已删除返回空意图的伪 `Production` 策略 | 生成帧是外生市场路径，不受策略订单反向改变；录制回放队列位置以 front/back 界表示。账户健康、计数器与初始空账户 reconcile 是明确模拟假设，不能当实盘恢复证据；生成参数校准和真实样本外证据仍缺失 |
| 经济与容量 | 离线财富/费用计算、配对回放和 markout 工具 | 实际账户费率、funding/退出、连续封口、样本外收益/尾损和目标主机容量证据缺失 |
| 部署与运维 | 公开只读 shadow/census、服务配置、WAL/恢复和保护组件 | Binance maker 主服务、watchdog、制品/配置发布、升级回滚与目标 Linux 主机验收未形成完整交付 |
| 文档与样例 | 最终设计、运行手册、状态页、连接清单及示例配置 | 配置合同和 CI/部署范围须与唯一设计逐项一致；旧资料和一次性研究程序尚未完成归档/删除判定 |

## 本轮源码检查（2026-11-14）

- 删除了 `mm-sim` 中返回空意图的伪 `Production` 策略、重复且递归校验的 `ProtocolBinding` facade、依赖已删除归档样本的旧测试，以及非 Binance 行情回放分支。
- 录制与生成市场都进入 `exchange-connectors::sim_replay`：Post/Cancel/Amend/Reduce 使用同一持久命令准入与虚拟执行；Receipt/Fill 经 canonical 私有事实入口回写，事实拒绝会终止模拟。
- `cargo check --workspace` 与 `cargo check -p exchange-connectors --example market_replay` 通过；行情工具 Python 文件通过语法解析。本轮没有运行测试。
- 编译结果不代表模型校准、联合转移误差、隐藏队列、真实账户闭环或目标主机部署已验收。

## 收敛状态

目标仍是三个 crate：`exchange-connectors`、`mm-core`、`mm-sim`。旧 crate 的删除已反映在当前清理方向，但旧代码、重复边界、fixture、工作流和脚本仍需按最终设计逐项处置。历史目录不应被活动运行、构建或通用测试依赖。

模型入口收拢记录：主程序通用 `model` Job 分派及 `Job` 中所有平行拟合变体均已移除；唯一拟合编排是 `calibrate-release`，唯一发布输入/构建/制品是 `ReleaseBuild` → `build-release` → `ModelRelease`。有限 Bayesian/SMDP 保持显式参考用途。拟合与发布仍是两个有审计输出的阶段，发布误差估计必须有来源；完整一键流水线及真实/独立误差证据仍未验收。

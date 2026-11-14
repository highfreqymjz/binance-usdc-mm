# 当前实施状态

本页对照 [最终设计](FINAL_SYSTEM_DESIGN.md) 记录源码现状。仓库处于清理和整合过程中；本页只声明静态源码可确认的能力，不把存在代码、合成样例或未执行的检查写成运行验收。没有运行测试、构建、模拟或 CI。

## 源码能力与缺口

| 范围 | 源码中可确认的能力 | 尚未满足的完成条件 |
|---|---|---|
| Binance adapter | Binance public/private wire 解析、REST/WS、registry、能力合同、规范化事实和单写者执行门；生产配置统一使用 `execution::Binding`，不存在平行 `ProtocolBinding` facade | Session、Driver、MarketAdapter 等仍有 venue 条件分支，需逐条核对扩展边界；目标账户及主机上的恢复/停机证据未提供 |
| 单一账本与执行 | Engine、订单状态、账务、WAL、预算、fencing、恢复状态和风险门 | 需逐条核对 §15 的 admission、重启和故障语义与真实调用路径；目标账户及主机上的恢复/停机证据未提供 |
| 市场输入与规范化 | Binance 录制读取、协议解码、canonical Book、精确单位、序列/快照处理 | 主分支仍有旧行情研究工具和依赖已删除归档样本的测试，需继续清理；不影响 Rust 主工作区编译 |
| 模型与离线求解 | 主程序 `calibrate-release` 是唯一拟合编排入口，以统一数据集切分/Plan 完成声明的扩散、Hawkes、延迟和观测拟合，生成 `ReleaseBuild` 与带 dataset/plan/report hash 的校准报告；主程序 `build-release` 唯一生成 `ModelRelease`，`verify-release` 校验/重建；`core-model job` 不再含并行拟合分派；有限 Bayesian/SMDP 结果标为 `reference_only`；`Program::compile()` 与 `compile-diagnostic` 只供诊断 | 校准报告与 `ReleaseBuild` 分开保存，需由操作流程共同归档；公开数据没有私有队列/延迟证据时模板先验保留；真实数据校准、独立参考对照、误差证据及可复算发布证据仍缺失；未运行构建或验证 |
| 模型诊断 | 观测投影、内容批次、训练导出、预测/结果评分；录制和 QR-Hawkes/adversarial 生成帧进入同一 Binance `sim_replay` Session/Engine 决策入口 | 实时只读消费和逐事件定位报告尚未闭合；市场 gap 会持久写入 `ModelUnavailable`，能否重暖取决于 release 的 recovery contract；生成模型仍需独立校准证据 |
| 模拟 | `sim-replay` 按生产 Session→Engine→持久 `take_command` 准入处理 Post/Cancel/Amend/Reduce；虚拟延迟/队列 venue 将成交与 Receipt 作为 canonical 私有事实回写。录制输入 `sim-replay` 与 QR-Hawkes/adversarial 生成输入 `sim-generate` 共用该入口。mm-sim 独立 L3 撮合只保留基线/反事实实验；已删除返回空意图的伪 `Production` 策略 | 生成帧是外生市场路径，不受策略订单反向改变；队列不确定性以 front/back 界表示。账户健康、计数器与初始空账户 reconcile 是明确模拟假设，不能当实盘恢复证据；生成参数校准和真实样本外证据仍缺失 |
| 经济与容量 | 离线财富/费用计算、配对回放和 markout 工具 | 实际账户费率、funding/退出、连续封口、样本外收益/尾损和目标主机容量证据缺失 |
| 部署与运维 | 公开只读 shadow/census、服务配置、WAL/恢复和保护组件 | Binance maker 主服务、watchdog、制品/配置发布、升级回滚与目标 Linux 主机验收未形成完整交付 |
| 文档与样例 | 最终设计、运行手册、状态页、连接清单及示例配置 | 配置合同和 CI/部署范围须与唯一设计逐项一致；旧资料和一次性研究程序尚未完成归档/删除判定 |

## 收敛状态

目标仍是三个 crate：`exchange-connectors`、`mm-core`、`mm-sim`。旧 crate 的删除已反映在当前清理方向，但旧代码、重复边界、fixture、工作流和脚本仍需按最终设计逐项处置。历史目录不应被活动运行、构建或通用测试依赖。

本次源码检查执行了 `cargo check --workspace`，编译通过；按要求未运行测试。该结果只证明 Rust workspace 当前可编译，不能判定设计已完整实现、系统可实盘，或模型有经济优势。关闭条件以[最终设计 §16.3–16.4](FINAL_SYSTEM_DESIGN.md) 为准；具体启动、准入、恢复与主机部署边界见[运行手册](OPERATIONS.md)。

模型入口收拢记录：主程序通用 `model` Job 分派及 `Job` 中所有平行拟合变体均已移除；唯一拟合编排是 `calibrate-release`，唯一发布输入/构建/制品是 `ReleaseBuild` → `build-release` → `ModelRelease`。有限 Bayesian/SMDP 保持显式参考用途。拟合与发布仍是两个有审计输出的阶段，发布误差估计必须有来源；完整一键流水线及真实/独立误差证据仍未验收。

# 同核生成元、未来路径与服务器时间 P0 本地核验

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

> 证据索引（2026-11-20）。本地同核状态与服务器时钟，供核对决策、风险资源及请求窗口。 下文的日期、SHA 和运行结果按原记录解释。[当前实施状态](../IMPLEMENTATION_STATUS.md)

远端基线 `f81fff3d09d77b8107f4c178036aeff36a4f47fc`，本地既有 P0 起点 `26854c2c51c510010a2c42388f4714c142e4f55d`。逐 Owner 草稿由 #107 按依赖堆叠，验证范围为本批集成源码。最终设计 §16 按同一冻结 Release 重新验收。

| Owner | 本批源码与反例 | 尚需验收 |
|---|---|---|
| #107 | 冻结 [JointGeneratorOnPotential v1](../../AGENTS.md) 输入、输出、秒、模型货币单位、适用域与 Unknown。审查时绑定最新基线、证书和实际来源。 | 同一 SHA 的完整 §16 结果 |
| #96 | 同 K 的有限点生成元，保留 phase 与完整 pending、物理状态、扩散、财富和风险，仅商掉诊断性的发生时间；分支溢出报告不同分支数和限制。 | 东京容量是否消除、一般 QR/Hawkes/扩散的弱首达与值误差、Own Fill |
| #56 | [实数商核、相同联合观察概率、财富和路径风险，以及有限残差点式](https://github.com/highfreqymjz/binance-usdc-mm/blob/748f9cb52cc1ae8b78ee3449de79e5c33550392d/docs/MATHEMATICAL_ACCEPTANCE.md#18-后验等价合并与生成元点证书56-审查材料)。 | 独立复核、生产浮点误差预算和完整 Proof A/B/C |
| #58 / #110 | 当前风险 Clear 的预算叶子或提前截止续行仍 Unknown；T/g 后尚有终端残余时不能用价值表代替路径证书。取消 W<T 的提前处置求解。无 refill 限制图和模板域包络均不得当作全部安全策略上界。 | 一般同策略续行、首达、ADL、失联、处置失败与账户现金流证明 |
| #108 / #54 | 官方时钟回执使用单调时间、墙钟锚点、偏移适用域和准入、超时。缺失、越界和过期拒绝新增风险；跨窗时要求所有基线。真实发送以新时间重新核对并沿原流程 reserve 和 durable-before-send。 | 目标 Binance 实际账户、429/418、时钟漂移和保护发送实测 |
| #109 / #111 | 现有 no-send Shadow 输出 ComputeDeadline 次数、观测最大 ingress lag、进程 RSS 峰值。现有分阶段直方图继续使用同一循环的单调时钟。 | 同一 Release 的东京 Shadow、背压与全阶段样本数量/P99.9；无 Proposal 样本不能填通过 |

旧时钟证据的新增字段使用缺省缺失、缺失时不序列化，便于旧记录读取和原格式校验；需要新的监测回执才具备新增风险请求时间证据。后验保持原序列化结构与诊断代表时间，浮点舍入与跨版本缓存适用性按证书范围验证。没有新增 Real 授权或概率风险委托。

## 验证口径

- 本机离线 `cargo check --workspace --lib --bins --features exchange-connectors/offline-tools --offline`。
- 隔离源码副本人工运行新增的后验、有限生成元、服务器时间/计数跨窗与路径截断断言。副本仅屏蔽不相关的基线失效测试模块，用于执行本批定向编译检查；工作区全特性离线检查已通过。部分旧版本 checkpoint 测试已移除，需补充当前版本回归覆盖。全量测试结果以实际运行记录为准。
- Linux §16 的 `EngineeringOperational`、真实 Release 的 `ModelSupported`、真实经济 `EconomicPositive` 均为 **NotVerified**。未执行真实订单、CI、交易仿真或目标 Linux 测量；不关闭生产 Issue。

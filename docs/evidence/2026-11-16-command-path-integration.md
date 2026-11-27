# 命令、完整后验与路径资源集成记录

> 历史归档。下文保留当时的版本、命令与实测结果。当前目标见[最终设计](../FINAL_SYSTEM_DESIGN.md)，实现进度以[实现状态](../IMPLEMENTATION_STATUS.md)为准。

> 证据索引（2026-11-20）。命令在途时的仓位与资源，可用于核查撤改单的可执行前缀。 下文的日期、SHA 和运行结果按原记录解释。[当前实施状态](../IMPLEMENTATION_STATUS.md)

基线 `c0cf8b3c9c17c053bd51f87c29c061d8254fd2c5`；工作分支 `fix/107-remaining-acceptance-20261116`。对应最终设计 §3–7、§9、§14.3、§16。以下是本批真实修改及验证范围，不是 §16 完成声明。

## 替换与实际合同

- 完整 `ThetaMeasure.masses` 保留所有 θ，不再用前 n−1 个浮点数反推最后一项。风险线性门槛按精确二进制乘积和比较；小正支持丢失拒绝。
- Catalog 显式保存每条命令、依赖、状态、目标和代际。物理生效位、订单实际激活优先级随隐藏分支保存；ACK、订单 id 和 Prepared 不被当作生效时间。独立 SlotPrice/CommandPrice 替代共享阶梯。改单期间风控 reservation 最大价不作为旧单的真实限价。
- Builder 从明确 seed catalog 做可达闭合，枚举合法模板与并发命令。容量不足明确拒绝，不通过缩成单手获得资格。真实 Core 本地准备/持久发送状态与交易所物理生效分离；删除本地准备/发送的指数危险率。
- `PathRiskState` 随物理分支累积持仓时间、敞口、财富与首次越界。通知只传递/条件化，不重复计财富或退还预算。确定性全段证明检查原始 K 全域常量漂移、恒零扩散等前提；端点安全不证明路径安全。
- 来源到可见坐标的映射成为必填模型合同；silent/private/completion 不额外揭示行情。连续段先于终点事件，消息 reset 不再错误放到区间起点。已知时间与 receipt age 有独立确定性运输。已经济吸收的处置终态单独运输风险时钟，删除任意改时间的 alpha helper。
- 长期学习报告经原 Core 转移执行到准确的 WAL sequence/chain cut；停止在截止记录，不解码后续撕尾。归档改变、错链和缺段仍拒绝。
- Dense observed 评分限定为诊断，不能用于 Joint 或产生联合市场资格。Session 零调用测试安装旁路已删除。
- 删除无生产消费者的 `joint/certificate.rs` 和仅检验其算术的旧测试。该 API 曾仅凭合法格式的证明 hash 输出 `rigorous=true`；删除后不再保留这种资格标签或兼容入口。
- 实际 `Decision`/Proposal/WAL 与 Status 增加必填候选误差报告。Joint 仅在同一继续价值下，全部已报告候选的 Q 上界与被选可实施策略下界齐全时计算候选内 gap；有限系数误差不升格为连续问题保证。候选外 scope gap 保持 Unknown，并列明价量、档位、管理及复核时刻的遗漏。
- 活跃 posterior 的模型迁移要求原始 `SeedLaw`；未决事件按完整物理/财富/reset/交付语义匹配，不能沿用 BFS 旧数字索引。旧模式的连续、隐藏、观察、生效及本地状态语义一并比较；真实 law 改变须从因果证据重过滤，安全拒绝不代表重过滤能力已完成。
- State25/Release11/Joint4/Builder11 不兼容旧合同。fixture 经实际 Rust State decode/encode 和 checkpoint digest 一致性生成；原始资金/WAL 证据不删除。

## 当前检查

- `risk::path_risk_tests`：7/7 通过。
- 中间节点 workspace all-targets offline-tools 编译通过；不代表此后所有并行修改已经通过。
- runtime：20/20 通过。known command 运输和连续→终点事件顺序已修正；有限尾部期望与误差核对按真实新算子重新推导，未放宽输入校验。
- 学习报告：8/8 通过，覆盖冻结截止/错链/后续撕尾；预测 JSON 已迁移完整 θ/命令/风险字段。
- Dense/Joint 校准隔离：Core 与 Connector 两项定向反例各 1/1 通过。
- Joint notification 中间节点已达 43/43，覆盖跨排名命令身份和完整价格/优先级合同；随后公开连续条件化时钟及改单取消语义仍有修改，最终结果待重跑。
- Core `engine::learning_tests`：18/18；`safe_exit`：12/12。旧 schema/slot 测试输入已完整迁移，未关闭严格合同验证。
- workspace all-targets（含 offline-tools）在中间节点通过；不覆盖之后新增的改单终态改动。
- 未运行 CI、策略仿真或真实下单。本批尚无目标 Linux 证据。

## 仍未实现的完整目标

1. 一般连续 t/X/r 的可认证价值 evaluator。现 alpha family 固定物理 chart 内支持连续后验质量；精确时间/物理节点匹配仍不能覆盖任意真实收包。
2. 由同一未归一化 first-local-arrival 核同时导出预测和实际条件更新：源到达/载荷、连续观察测度、共同数值分割、随机停时和统一误差仍缺。来源掩码修复不能代替这些能力。
3. 全随机路径首次越界、强平/ADL/失败与一般清算 g。确定性路径证明不能外推随机尾部；未知保留。
4. 真实 action-conditioned 前瞻统计与经济资格、全部合法动作覆盖及候选外差。档案真实性、参数 hash 和历史得分不等于未来经济支持。
5. 最新目标 Linux 完整 Decision Shadow、真实性能及获授权账户保护证据。没有完整真实自身订单样本或独立资金授权，不宣称真实盈利或下单许可。

本地生命周期事实若晚于最后可证因果过滤水位，保留 Core 真实命令并报告 ModelUnavailable；不能凭一次 Attempt 伪造此前区间的来源覆盖。这仍需完整本地观察/调度合同，不是最终运行能力。

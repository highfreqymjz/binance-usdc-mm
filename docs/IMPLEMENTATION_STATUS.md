# R4 实施交接、顺序与验收（2026-12-09 UTC）

唯一数学：[FINAL_SYSTEM_DESIGN](FINAL_SYSTEM_DESIGN.md)。权威：[SYSTEM_INVARIANTS](SYSTEM_INVARIANTS.md)。本次设计更换算法，未修改 Rust 生产代码，未编译、未部署、未变更授权。源码审计基线 [b1ae6f8c / #704](https://github.com/highfreqymjz/binance-usdc-mm/commit/b1ae6f8cd4f219690e88335fc8994aaf559571fa)；此前工作进展见[旧状态固定证据](https://github.com/highfreqymjz/binance-usdc-mm/blob/ce7c0230de74f371318d5a3024d942ba78e3e299/docs/IMPLEMENTATION_STATUS.md)，不作为执行指令。旧工作树报告 55 项局部测试通过，不是本合同/最新 SHA 的验收。当前所有任务按新合同 NotVerified；不能将旧仿射/事件树的实现标为新计算完成。

## 现有可复用与实际阻塞
- 保留权威 Core、协议、订单代际、WAL、durable Attempt、Watchdog、真实资本/已用额度、X/M 与已识别路径现金风险原语；现有 terminal 责任、private FIFO/竞争时钟和公共 QR-Hawkes/在线更新是复用起点，按实际消费者核对。
- #704 已实现部分私有队列转移、竞争风险、经济尾部、T/C 方法；其事件树传播、Mark 固定覆盖门、旧参考表调用和未完成命令后继不是新实现。生产参考发布仍缺、联合评分仍有旧区间门、私有新标签未接通；不能部署普通经营。
- 现有 Special 历史与真实现金保留；前瞻分支/第二槽/日历资格应退役。风险仍为现行 BBO 暴露代理，去噪风险不在本次授权内。

## 唯一任务顺序与关闭证据
| 顺序 | Issue/负责人 | 真实交付 | 状态 |
|---|---|---|---|
| 1 A0 | #485/#406 | 冻结 stage/project/row/evaluate/score/epochs；唯一集成、workspace 编译、现有真实权威接口 | NotVerified |
| 2 A5 | #410 | X/M、统一逐事件奖励、真实资本/费用/普通 Funding、处置模式与残余责任；删除 Special 前瞻 | NotVerified |
| 2 A6 | #409 | 本合约条件事件/联合标记、FIFO、生效/ACK 竞争、在线拟合，提供 A1 输入 | NotVerified |
| 3 A1 | #407 | 非笛卡尔联合聚合、CSR L/b、完整条件后继、反应式转移，按需 T/C，不再使用事件树 | NotVerified |
| 4 A2 | #407 | 唯一稀疏后向 Euler、终端及 Funding、中心化/误差、相容 π/V 与实际发布 | NotVerified |
| 5 A3 | #407 | 真实联合合法 plan→stage→查表 A→Desired/Diff；去全局区间门、固定候选、H；正机会及补单生产 fixture | NotVerified |
| 6 A6/A4 | #409 | 冻结/成熟标签→新发布→下一评分；资源和实际覆盖、热路径 P99、非阻塞发布 | NotVerified |
| 7 | #411 | 删除被替代代码、配置、生产消费者及旧文档；同版恢复/历史保全 | NotVerified |
| 8 A7 | #408 | 独立第一阶段资格验收；批准后才有第二阶段真实经营 | NotVerified |

A0 协调唯一文件所有者，独立 worktree，禁止共享可写 checkout。A5 与 A6 非冲突原语可并行，A1 可用明确解析 fixture 开发但必须消费真实 A5/A6 后才能通过。A4 非冲突基础工作与独立审查可并行；不要再完成被替代的旧 A2/A3。每次交付更新本表与本轮真实 SHA/调用链/结果/阻塞，不积累平行规范。目标机实测必须绑定真实源码、构建、配置、模型、WAL/授权。

## 第一阶段：生产资格（不要求已证明盈利）
1. 通过完整 workspace check/test、release 构建；独立数学反例见最终规范 §8，包括正机会实际 Desired、Keep/撤改、真实补单、联合多 lot、风险/资金边界、无关缺失不阻塞。测试只用解析/确定性 fixture 和真实观测的前瞻预测核对，不建回测或模拟成交系统。
2. 权威协议、账务、账户、合法域、durable Attempt、围栏、Watchdog、同版恢复、旧义务/已用额度迁移及配置真实核对。不得为达到资格绕过安全。
3. 目标机实测有意义的 cut→Diff P99≤5ms（含排队）、纯计算、WAL、发送/生效、资源峰值、报价搜索覆盖和后台发布耗时。缺少现场机器证据时 NotVerified；任何只读/目标机测量仍按现有权限，不能自动启动普通发单。
4. 维护者核对实际经营资本、风险/停止与保护权限、T/T_g、旧实例和待部署 SHA，明确批准后按 OPERATIONS 新实例交接。不存在先证明 Alpha 才批准收集真实数据的循环。

## 第二阶段：授权内真实经营研究
真实在簿率、空档原因、成交/撤单/补单、队列、markout、预测 T/C、费用/Funding、净财富、条件误差及新发布消费。按真实依赖与样本不确定性评估是否继续；不设固定 500/2000 笔门、固定利润或收益保证，不据缺少正样本断言市场无 edge。所有者事先批准资本、保护及停止标准；没有授权不能上线或增加风险。阶段一可 PASS 而阶段二 NotVerified；后者不能伪造，真实证据到齐才关闭 #408/总合同。现有风险、亏损锚、杠杆及已用额度保持不变。

## 记录规则
每个工作包记录：base→SHA/PR、负责文件、实际消费者、数学/协议/编译证据、已删除项、当前覆盖与阻塞、下一步。历史仅保留 Git；最终只有数学、权威不变量、当前实施与运行/部署手册，不另写旧算法或过渡方案。

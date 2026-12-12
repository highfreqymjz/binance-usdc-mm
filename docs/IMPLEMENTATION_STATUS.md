# R4 实施现状与验收

唯一数学：[FINAL_SYSTEM_DESIGN](FINAL_SYSTEM_DESIGN.md)。权威不变量：[SYSTEM_INVARIANTS](SYSTEM_INVARIANTS.md)。现行合同：#485 的 2026-12-12 最终约化决定。本页只记录现状；历史只在 Git。

## 版本

STATE 221、MODEL 62、SNAPSHOT 127。旧实例保留原 WAL、快照和账务材料，由对应版本读取；新实例用新目录、新 WAL 和新授权。

## 生产价值链（现状）

真实 cut → `Engine::local_continuation_from_facts` → `release_from_facts`：冻结模型的条件分区随模型一次确定（无分区试解、无精度重建、无策略迭代）→ `ProductionLaw::from_model` → `decide::exposure` → `publication::build`：

1. 普通段：有限承诺参考策略（`reference::committed_reaction`、`ReactivePolicy::finite_commitment`，减仓侧 |q| 的库存吸收预算与声明的被动减仓反应 `absorbing_reaction`）下的稀疏生成元，按可达质量与边界现金宽度排序扩展，按实测单位成本为认证、矩传播和发布预留资源后停止；未展开行是首次退出边界，由 `ProductionLaw::boundary_certificate`（已承诺订单与库存的最坏现金包络、清算费、Funding、资金门槛）认证，否则 Unknown。
2. 局部生命周期：普通段只到本次发布自身的有效期终点 `bridge_ns`（T、下一 Funding 窗口、时钟证明、费率表有效期中最早者），其后切换为撤单并减仓的有限授权续值（`DisposalPolicy`）直到 T_g，包括撤单竞争中的迟到成交与全部责任。这是声明的参考续值（最优值的下界），不撤真实订单。
3. 累计现金一、二阶矩均匀化（`value::reward_moments`），强连通分量用精确势函数约化可抵消循环、跨分量按目标行恢复，分量以前驱计数工作队列 O(N+E) 解析；单侧现金下界；矩导数时间插值。
4. 决策在 cut 的共同真实财富读取对数区间，即时成交现金按 m₂′=m₂+2c m₁+c² 并入；B=Q̂(a)−Q̂(a₀)−ε_a−ε_{a₀}，先 B>0 再最大化。

已删除：财富坐标/WealthKey/财富插值、Schur、居中求解器、条件分区全量重解与 refine 循环、发布内策略迭代及其测试副本。

## 未完成与阻塞

- 低维库存吸收续值（(q,ξ) 上 −L_T h₁=b₁、−L_T h₂=b₂+2D_T h₁）及其余项界：未实现；按合同在可用前使用同一有限授权终端续值。
- 局部 H 的增量延伸（同一冻结生成元上延长 H 并共享动作端点）：未实现；当前 H 取发布有效期终点。
- `committed_boundary` 以交易所价格上限取最坏包络，严格对数下可能使大量边界行 Unknown；是否可用须在已知正 B 生产 fixture 与目标机上核对，若严格对数不可用应报告目标/模型不相容，由所有者决定。
- 本轮按维护者要求只做编译（`cargo check --workspace --all-targets --all-features`、release 构建、Linux 交叉构建），未运行测试。exchange-connectors 15 项发布用例与 5 项长耗时用例的现状见 [测试合同复核](R4_TEST_CONTRACT_AUDIT.md)，均 NotVerified。
- 目标机无发单检查、cut→Diff P99、发布耗时与资源：NotVerified。
- 未部署、未发单，无风险或授权变化。

## 第一阶段：生产资格（不要求已证明盈利）
1. 通过完整 workspace check/test、release 构建；独立数学反例见最终规范 §8，包括正机会实际 Desired、Keep/撤改、真实补单、联合多 lot、风险/资金边界、无关缺失不阻塞。测试只用解析/确定性 fixture 和真实观测的前瞻预测核对，不建回测或模拟成交系统。
2. 权威协议、账务、账户、合法域、durable Attempt、围栏、Watchdog、同版恢复、旧义务/已用额度迁移及配置真实核对。不得为达到资格绕过安全。
3. 目标机实测有意义的 cut→Diff P99≤5ms（含排队）、纯计算、WAL、发送/生效、资源峰值、报价搜索覆盖、正机会可估率、沉默原因分类、后台发布耗时、生成元扩展、矩传播与直接枚举成本。缺少现场机器证据时 NotVerified；任何只读/目标机测量仍按现有权限，不能自动启动普通发单。
4. 维护者核对实际经营资本、风险/停止与保护权限、T/T_g、旧实例和待部署 SHA，明确批准后按 OPERATIONS 新实例交接。不存在先证明 Alpha 才批准收集真实数据的循环。

## 第二阶段：授权内真实经营研究
真实单/双侧在簿率（授权时间与可观测时间分母）、空档原因、库存损益与 BBO 风险代理对照、成交/撤单/补单、队列、markout、预测 T/C、费用/Funding、净财富、条件误差及新发布消费。按真实依赖与样本不确定性评估是否继续；不设固定 500/2000 笔门、固定利润或收益保证，不据缺少正样本断言市场无 edge。所有者事先批准资本、保护及停止标准；没有授权不能上线或增加风险。阶段一可 PASS 而阶段二 NotVerified；后者不能伪造，真实证据到齐才关闭 #408/总合同。旧实例的风险记录按原版本保留；新实例以专用动态权益和独立保护授权启动。

## 记录规则
每个工作包记录：base→SHA/PR、负责文件、实际消费者、数学/协议/编译证据、已删除项、当前覆盖与阻塞、下一步。历史仅保留 Git；最终只有数学、权威不变量、当前实施与运行/部署手册，不另写旧算法或过渡方案。

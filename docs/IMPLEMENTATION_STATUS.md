# v1.0 实施现状、发布阻塞与后续优化

唯一数学：[FINAL_SYSTEM_DESIGN](FINAL_SYSTEM_DESIGN.md)。权威不变量：[SYSTEM_INVARIANTS](SYSTEM_INVARIANTS.md)。本页只记录现状，历史只在 Git。

## 版本

产品版本 1.0.0（两个 crate、Cargo.lock、运行日志与网络标识均取 `CARGO_PKG_VERSION`）。内部兼容性版本独立：STATE 221、MODEL 62、SNAPSHOT 129、ONLINE_STATS 10。旧实例保留原 WAL、快照和账务材料，由对应版本读取；新实例用新目录、新 WAL 和新授权。

## 生产价值链（现状）

真实 cut → `Engine::local_continuation_from_facts` → `release_from_facts`（冻结模型的条件分区随模型一次确定）→ `ProductionLaw::from_model` → `decide::exposure` → `publication::build`：

1. **普通段 [t,H)。** 采用有限承诺参考策略（`reference::committed_reaction`）。
   - 生成元逐转移检查双侧剩余成交势函数 P_b=max(R_b,R_a−q,0)、P_a=max(R_a,R_b+q,0)（`joint_fill::State::commitment_potential`）。
   - 库存吸收反应（`reference::absorbing_reaction`）的数量取库存信念的下确界，并截至 LIMIT 过滤与 Mark 价格带内。
2. **扩展与首次退出边界。** 扩展按 h·ΔV/ĉ 排序（h 为可达质量启发）。
   - 未展开行由 `committed_boundary` 认证：Maker 成交总量受 P_b、P_a 约束，费用分列，资本含吸收单。触发的逐仓强平（逐仓且不自动追加保证金时）按 q=0 包络 − E_X − Funding 上界给出有证下界，证明见规范。
3. **吸收续值 [H,T)。** 使用 `release::AbsorbingContinuation`：只保留不超过已见 |q| 的合法被动减仓 Maker 单。|q| 不单调（撤单生效前仍可能成交），路径有界性来自承诺势函数；在完整生成元状态上运行，不是带认证误差的低维投影。
4. **处置 [T,T_g]。** 使用 `release::DisposalPolicy`。
5. **视界 H。** 由 `publication::build` 选定：普通段生成元只在 `bridge_ns` 上限构建一次（`SharedOrdinary`），各候选 H 只重算切换、续值与传播；优先认证全部基准状态，再比较覆盖质量与起点误差，保留其余行的 Unknown。每个普通段同时发布 r_H=e^{HL}g（`ReleasedMoments::unresolved`）。
6. **矩传播与读取。** 累计现金一、二阶矩均匀化（`value::reward_moments`）。
   - SCC 精确势函数加跨分量恢复，前驱计数工作队列 O(N+E)；单侧现金下界；矩导数时间插值。
   - 对数读取取 Taylor、κ(ρ) 二次包络、终端下界与 Jensen 的交集。
7. **决策。** 在 cut 的共同真实财富上读取对数区间；即时成交现金按 m₂′=m₂+2c m₁+c² 并入；B=Q̂(a)−Q̂(a₀)−ε_a−ε_{a₀}，先要求 B>0，再取最大。

不存在于生产中的结构：财富坐标、WealthKey、财富插值、Schur、居中求解器、条件分区全量重解与 refine 循环、发布内策略迭代、独立 Learner/Shadow 进程、回测与模拟成交。Trader 进程内的在线学习（`control-learner.json`、`public-learner.json`）仍有生产消费者，予以保留。

## 发布阻塞（v1.0.0 标签前必须关闭）

1. **完整测试未运行。** #886–#889 合并后只做了编译（`cargo check --workspace --all-targets --all-features`，release 与 Linux 交叉构建），一项测试都没有运行。
   - 已知 exchange-connectors 有 24 项失败，原因是测试夹具缺少 `liquidationFee`；修复 bc5bd593 之后的结果仍为 NotVerified。
   - 5 项长耗时用例也没有跑。维护者本机不能运行测试，须在 CI 或其他机器上执行。
2. **生产链核验：NotVerified。** 待核验的项目：
   - 正经济机会走完 Release→Decide→Desired→durable Attempt 全链；
   - 持续挂单，以及部分成交后补单；
   - 清算责任与账务；
   - WS 执行、Watchdog、恢复。
3. **报价覆盖：NotVerified。** `committed_boundary` 以交易所价格上限取最坏包络，在严格对数目标下可能让大量边界行成为 Unknown。须用已知正 B 的生产 fixture 和目标机实测核对。若严格对数目标不可用，应报告目标与模型不相容，由所有者决定。
4. **目标机无发单验收（v1.0.0-rc.1，东京）：NotVerified。** 须实测：
   - CPU、RSS、价值发布耗时（H 折半会重复构建）、报价覆盖、正机会可估率；
   - cut→Diff P99 ≤5ms（含排队）。
5. **未报告成交的联合信念：已实现（未编译、未测试）。** `QueueBelief` 持有 (A, U) 联合律：U 为上次私有回报以来越过队首的服务，FIFO 下仅 A=0 处 U>0；`serve`、窗口 `settle`、`remove`/`cap`、混合都保持联合律，窗口中服务越过 A 视为订单整体成交（U 饱和）；私有回报扣减 U（`after_report`）。`StageCut` 按 f=min(Q,U) 在计划发送前施加隐藏成交（库存、Maker 费现金、未报告记录、Amend 冲减）。保留的声明近似：单侧 (A,U) 与命令相位按命令年龄条件独立；两侧乘积。
6. **基准覆盖优先与同切面 Stage 复用：已实现。** 发布覆盖按 Keep/Wait → 上一提交赢家 → 定义域顺序访问（`decide::exposure` 接收上一赢家）；基准 Unknown 仍结束决策（无基准无法认证 B）。实时决策保存赢家与基准在决策切面的 staged 律（`Decision::chosen_states`，运行时字段），成交预测直接读取，不再对同一切面重复 Stage。
7. **新实例：未开始。** 包括全新 SOLUSDC 生产实例的配置生成、新 WAL、独立启动授权、旧实例归档与完整核账，以及账户负责人的明确批准。

## v1.x 后续优化

### 实盘启动与首份发布

- 启动沿用 WAL 分池计数、未决借记和限流状态。配置生成保留最后一笔 REST 响应和 WS 会话响应中的累计计数。缺少可靠基线的窗口不开放，其他池独立准入。状态中的 `runtime.request_waits` 按池给出恢复估计。
- 估值绑定同一 WAL 切面上的 Mark 收据、市场记忆和条件价格响应。独立 QR 回归不参与准入。安装后的首批 Hawkes 驻留观测可单独发布。价格响应缺失时保留具体原因。
- 学习线程使用普通低优先级，按实际 CPU、内存及事件积压准入。观测滞后保留监控。求解共享普通行，安装前核验有效期。持续发布和真实成交效果仍须以现场证据确认。

### 其他优化

- 真正的低维库存续值：在 (q,ξ,ℓ,f) 上带认证约化误差的投影。当前吸收续值在完整生成元上运行。
- H 的选择实测：共享生成元后每个候选仍重算续值与传播，须在目标机确认发布耗时。
- 吸收价量的经济选择：在低维状态上对等待、保持队列、合法 Maker 价量和授权处置取 argmax。当前用 Touch Maker 声明参考。
- 首次退出概率的严格计算：在保留集合子生成元上传播 h_B(H)。当前优先级中的 h 是可达质量启发。
- H 的增量延伸：在同一冻结生成元上延长 H 并共享动作端点。当前每个候选 H 都整体重建。
- 收紧 Mark 支持域：用有限时间条件矩界与首次退出概率代替"交易价格上限加最大基差"。
- 部分强平的成交价规律：只在真实清算数据足够时建立。当前用逐仓权益区间，不假设分布。
- 前台候选结果流式聚合：已实现。实时决策只保留基准、当前最佳、每类首个省略证据与聚合（计数、次优 A+ε、数值未分辨标志、模型 Unknown）；release 自身切面比较保留全部计划。DecisionRecord/WAL 结构不变。
- 破产认证：只在矩路径上。每行累计现金律覆盖全部后继、Funding 跳转与时间节点，读取时以 E[Y]≤0 ⇒ P(Y≤0)>0 及二阶矩矛盾在该行全路径律上认证，无需图闭包；节点值表只含有限值，原 `ruin_at_end/ruin_before_end` 死结构已删除（SNAPSHOT 129）。库存支持集合按切面逐一分类，单一库存破产不代表整个 Keep 为 −∞（`Selector::push`）。
- 运营与计算常量审计：已处理。误差预算不再固定拆分（每源以发布分辨率为精度目标，实际包络进入 B）；矩容差 δ=目标/2 由 log_growth 系数推出；`RELEASE_PASSES_PER_BRANCH=5` 为管线阶段计数；续发于有效期中点由求解至多用半窗的预算推出；遗留 `RefreshOutcome` 未产生变体已删除。协议、授权、独立保护与容量常量保留。
- 前台共享准备与 Anytime 联合搜索的收尾审计、分阶段资源计量（Stage/Generator/SCC/Propagation/Publication/Foreground/Learning）。
- 有效区域 Branch-and-Bound 剪枝：仅在实测直接枚举成为瓶颈时启用。

上面任何一项，只有在真实运行问题、经济收益、预测质量或性能证据表明需要时才实施。

## 第一阶段：生产资格（不要求已证明盈利）
1. 通过完整 workspace check/test（CI 或非维护者本机的等效环境）、release 构建；独立数学反例见最终规范 §8，包括正机会实际 Desired、Keep/撤改、真实补单、联合多 lot、风险/资金边界、无关缺失不阻塞。测试只用解析/确定性 fixture 和真实观测的前瞻预测核对，不建回测或模拟成交系统。
2. 权威协议、账务、账户、合法域、durable Attempt、围栏、Watchdog、同版恢复、旧义务/已用额度迁移及配置真实核对。不得为达到资格绕过安全。
3. 目标机实测有意义的 cut→Diff P99≤5ms（含排队）、纯计算、WAL、发送/生效、资源峰值、报价搜索覆盖、正机会可估率、沉默原因分类、后台发布耗时、生成元扩展、矩传播与直接枚举成本。缺少现场机器证据时 NotVerified；任何只读/目标机测量仍按现有权限，不能自动启动普通发单。
4. 维护者核对实际经营资本、风险/停止与保护权限、旧实例和待部署 SHA，自行用 `mm-deploy.sh start` 启动（OPERATIONS）。T/T_g 为每个发布内部滚动视界，不再配置。不存在先证明 Alpha 才批准收集真实数据的循环。

## 第二阶段：授权内真实经营研究
真实单/双侧在簿率（授权时间与可观测时间分母）、空档原因、库存损益与 BBO 风险代理对照、成交/撤单/补单、队列、markout、预测 T/C、费用/Funding、净财富、条件误差及新发布消费。按真实依赖与样本不确定性评估是否继续；不设固定 500/2000 笔门、固定利润或收益保证，不据缺少正样本断言市场无 edge。所有者事先批准资本、保护及停止标准；没有授权不能上线或增加风险。阶段一可 PASS 而阶段二 NotVerified；后者不能伪造，真实证据到齐才关闭 #408/总合同。旧实例的风险记录按原版本保留；新实例以专用动态权益和独立保护授权启动。

## 记录规则
每个工作包记录：base→SHA/PR、负责文件、实际消费者、数学/协议/编译证据、已删除项、当前覆盖与阻塞、下一步。历史仅保留 Git；现行文档只有数学、权威不变量、当前实施与运行/部署手册，不另写旧算法或过渡方案。

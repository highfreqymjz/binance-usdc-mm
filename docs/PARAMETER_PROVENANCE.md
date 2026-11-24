# 参数来源合同

依据：#mm-status 中 Jacky 2026-11-23 的「最终方案」，以及 2026-11-24 美东 08:51、09:06、10:33 的三篇审查。2026-11-24 起替代 `examples/research-20usdc` 研究配置（已删除）。

规则：进入生产计算的每个数，只能有下面四种来源之一。律的来源写在 `LawProvenance` 里：`fitted`（带证据哈希，全零哈希被拒绝）或 `not_identified`（带原因）。只要发布用到未识别的律，就阻止一切新增风险的动作（`Artifact::unidentified_laws`），Shadow 照常估值。

1. **交易所或账户事实**：合约规则、费率、余额、保证金、持仓、订单。
2. **真实数据拟合**：带样本身份、留出检验和实际消费者。
3. **明确的不确定性**：未识别的参数表示为后验域，并标记为 `NotIdentified`。可以照常估值，但没有经济资格，不据此新增风险。
4. **计算资源预算**：只限制计算量，不改变模型的数学定义；按实际机器资源和误差需求分配。

除此之外的数字一律删除，不能当作交易策略或统计事实使用。

| 生成器字段（旧研究配置值） | 唯一合法来源 | 消费者 | 状态 |
|---|---|---|---|
| 杠杆与初始保证金率（旧示例 1/10） | 唯一的账户政策 `contract.account_policy`：固定 5×、逐仓、单向、关闭自动追加；保证金率 1/5 由它派生 | 保证金、数量域 | 已实现：账户须与政策完全一致，否则停止新增风险；不发送账户修改请求 |
| `sizing.capital_product_atoms`、`initial_cash`（20 USDC） | 种子状态已核账的账户权益与可用保证金（`AccountResources`） | 可行数量域、QVI 资源 | 已实现：构建时数量域为交易所合法域与授权域的交集，决策时按实时可用保证金和权益过滤（现有持仓的理论保证金不视为可复用）；公开 Shadow 没有账户，只取交易所最小合法订单做假设估值；域为空时无 Post 动作，继续学习 |
| `maximum_loss_product_atoms`、`loss_budget`（10 USDC） | 明确的系统风险原则加交易授权，不由余额推出 | 风险资源 | 公开 Shadow 不设；Real 须另行授权 |
| `max_absolute_quantity_atoms`、`maximum_inventory_lots`（1） | 授权上限与账户可承担保证金的交集；决策时按实时保证金和在途敞口过滤 | 数量域 | 已实现：构建时取交集并覆盖种子库存；决策时由 Core 过滤 |
| `order_lots`、`levels`（2）、`post_offsets`（0…−3）、`maximum_commands`（4） | 当前合法价格与数量域，按需生成的执行状态 | 动作域、执行状态生成 | `order_lots` 已由账户推出；`post_offsets` 已改为实测盘口覆盖的每个距离格（0 到 −D 档，生命周期拒绝手填）；执行状态由动态物理核按需编译。`levels` 与 `maximum_commands` 是状态坐标的维度，须配合稀疏命令表示，待实现 |
| `queue_ahead_lots`（200/400）、`depth_ahead_lots` | 种子状态已提交盘口的实测：订单前方各价位累计量，以及订单所在价位的挂单量（按距离格，两侧平均）；θ 的 `queue_multiplier` 表示实际队列位置的不确定性 | 成交强度 | 已实现：声明值 `queue_ahead_lots` 删除，改为实测 `queue_level_lots`，生命周期拒绝手填；队列位置作为在线状态坐标尚未实现 |
| `receipt_seconds`（10 ms）、`activation_seconds`（5 ms）、私有通知速率（100/s） | 自身命令的真实回执；没有时，以实测网络往返为下界的不确定性 | 命令生效与回执 | 已实现：`command_delays` 单独记来源；构建子进程用自身订单证据中单命令方案的尝试到回执往返拟合（均值减 z 倍标准误仍为正才算可识别，设为 Fitted 并带证据哈希）；否则 `calibrate-release` 用实测 REST 往返作下界。依赖它的未识别律（私有通知、终态拒绝、撤改、Reduce）随之推出；私有成交通知延迟尚未拟合 |
| 公开通知速率（20/s） | 交易所时间与本地接收时间的联合统计（已有时钟偏差估计） | 公开投递律 | 已有估计路径，须替换声明值 |
| `displacement_bp`（−0.5） | 自身成交的 Fill–Markout 联合分布；没有自身成交时，用公开触及成交后的 Mark 位移 | 逆向选择 | 已实现：来源单独记为 `markout`。有自身成交时，构建子进程按决策聚类拟合成熟时刻 Mark 相对成交价的位移（对订单有利为正），取均值减 z 倍聚类标准误，设为 Fitted；否则 `calibrate-release` 用公开触及成交 markout 下界（NotIdentified） |
| `exit_ticks`、`failed_exit_probability`、`failed_exit_ticks`、`reduce_cross_ticks`、Reduce 结果律（196/3/1 每秒，98%） | 实时盘口的可执行深度，加自身退出的真实统计 | 处置与带仓续值 | Reduce 律已改为由种子盘口推出（`reduce_from_book`）：成交量为对侧在穿越范围内的可见深度，价格改善按成交量加权；生效和回执速率取自身执行先验；整体 NotIdentified。全零哈希的声明律已删除。`exit_ticks` 来源单独记为 `exit_cost`：有自身处置周期时（起始持仓、无挂单、经批准处置平仓）由构建子进程按每手 tick 成本拟合，取均值加 z 倍标准误为上界并设为 Fitted；`failed_exit_*` 只在稠密诊断中使用，联合 G_g 不读 |
| 终结目标与改单撤单速率（100/s、200/s） | 自身命令证据；没有时以实测往返为下界 | 命令竞态 | 已实现：未识别时由实测往返推出（见上行）；全零哈希的「已识别」声明一律拒绝 |
| `maximum_level_share`（50%） | 真实市场冲击与风险约束 | 数量域 | 待实现 |
| `minimum/maximum_review_seconds`（0.25/1 s） | 复核时刻作为优化变量；由信息有效期和计算时限确定搜索域 | QVI 动作 | 待实现 |
| `drift_bound_ticks_per_second`（1） | 拟合的价格过程与有依据的模型域 | 边界误差 | 待实现 |
| `hypotheses`、`regime_rates`、`z` | 拟合的统计误差；市场状态只能经时间外预测改善后加入 | 联合后验 | 统计误差部分已由拟合给出；`regime_rates` 在首次构建与重建时都在 mandate 上界内由窗口数据极大似然估计，训练段与留出段都改善才采用 |
| `maximum_branches`（256）、`maximum_pending`、`maximum_observations`、`materialized_*`、`maximum_states`、`maximum_actions`、`maximum_outcomes`、`maximum_depth`、`propagation.maximum_step` | 计算资源预算（内存、延迟、积压），按价值驱动精化 | 后验、FSP、QVI | 部分实现：`maximum_states`（求解与目录容量）由生命周期按进程 cgroup 内存余量 /2 / 实测每状态字节推出，替换 mandate 值；动作结果按概率降序精化；已编译行按 `materialized_states` 预算淘汰；一次决策的重试共享最短复核时限。分支、观测、动作、深度上限仍为 mandate 值 |

每一项实现时都要写明：真实来源、样本身份、实际消费者、未识别时的行为。

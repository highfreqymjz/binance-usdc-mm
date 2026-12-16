# 真实订单反馈与报价准入

本次静态追踪以 d1edd638 到 9c70c452 的改动为界。报价链使用同一时点已经可见的预测和成交事实。真实经营利润是验收数据，未证明它能自动优化整套策略。以下路径相对于两个 crate 的 src 目录。

## 观测到报价的消费者

| 组 | 真实观测及更新 | 发布和消费 | 不可替代的边界 |
| --- | --- | --- | --- |
| Market | 盘口、普通成交、事件包及停留时间经 public_learner、joint/online 更新 Parameters 的 beta、excitation、channels、packet_sizes 和 shared_direction | MarketLaw 的条件暴露、记忆与特征进入 condition::intensities、conditional_marks、surface 的路径权重和 reservations | 交易缺口、时钟中断和基底变化后，不能沿用失效记忆。ScoreGain 还用于标记分组及深度选择 |
| Queue | 深度增减及真实订单的已服务数量进入 QueueRemovalCalibration、DecisionLabels::mature 和 service.observe | queue_removal 和 service_law 进入 refresh_execution、allocation_probability 与 integrate_ranks | 公开成交只改变队列信念。自身成交以私有事实为准，竞争命令污染的窗口不能训练服务率 |
| Fill | 冻结预测与真实成交、已证拒绝及未成交按方向、操作、期限进入 placement_memory.update | PlacementRisk::shift 调整边际成交。finish_pair 将同窗同代两腿交给 observe_pair，association 调整联合质量，Query::calibrated 参与候选比较 | 不能用两侧独立概率乘积替代已观测的联合结果。单腿负收益仍可组成正收益双腿 |
| Markout | 成交归属和成交后触价进入 sample_price、price_tilt_reading。另有 markout.observe 的事后报告 | price_residual.tilt 进入 Cut 的路径估值和 Query::tilted_metered | 缺失后续价格不能填零。报告盈亏不直接当训练权重 |
| Execution | VenueAnswer::classify、observe_execution 分别处理 Post、Cancel、Amend 的命令时钟与回执 | confirmation_latency 提供阶段、拒绝、终止和未应答条件。prepare 与 integrate_ranks 计算各执行分支 | 中断时钟不能提供延迟观测。改单终止与拒绝分开。仅本地放弃不构成交易所拒单 |
| Execution | remove_pending_command 按同决策证书、对端命令及发送顺序记录 Delivery | Delivery::predict 生成 pair_handoff，进入第二腿可交付概率 | 第一腿已发、第二腿未写属于交付反馈。退休后释放准备状态，避免重复计入 |
| Inventory | 实际净仓、未决责任、退出深度、反向成交及资金费结算 | exit_depth.published 进入 disposal_depth，funding_horizon_from_facts 估计退出轮次。路径的 inventory_value、释放与续挂占用进入 capital_rate | 未确认撤单仍占用责任。退出深度、资金和最终发送检查不能由预测替代 |

## 防止重复和未来信息

- model_lifecycle/host.rs 的 observe_record 要求公开和私有学习水位一致。同一序号及哈希直接跳过，其余记录要求序号相邻。learner.rs 按决策原始 Core 序号和链哈希找回当时状态。
- private_calibration.rs 的 refused_post 要求发送时间、命令及代际、拒绝回执和零成交一致。finish_pair 核对同提交、版本、期限和观测时刻，再将先成熟一侧的结果交给对端。恢复跨检查点恰好一次仍需运行验证。
- surface.rs 先按期限、释放、延迟、价差和工作价检查。原始标签不符时，timeline.interval 可从有结束证据的事件区间重建。无法重建时不能将不同期限直接当作同一观测。成熟与活动来源共享距离计算、按起点去重。
- 模型发布利用 same_economic_law 比较预测依赖。代际变化仍须检查绑定和有效期。历史 touch_depth、report_delay、PhaseSelection 等字段有反序列化和证据校验职责。

## 候选检查的顺序和范围

1. 先验证授权和物理可估值性。普通与 FIFO 分支由 arithmetic_bounds 检查有限增益落在区间内，未决保守分支取下界。下界为正已保证增益为正，仍要求资本效率为正以处理除法下溢。三条路径分别拒绝非有限效率或返回未识别。
2. 先保存经济目标，再用资本效率、增益、库存时间和成交额的原有顺序判断能否胜出。保留影响价格排序、联合数量中心、算术不确定性和首个合法备选的准入。其余落选行记 20，不计非法。搜索预算节省后可能访问更多候选。
3. 单腿推迟核验时缓存符号和增益。联合候选先检查组合额度，已知非法前缀不再做组合保证金计算。仍需证明的前缀在使用前独立准入。资源拒绝和定价失败均不能当作订单非法。提交、发送时读取新账户和行情。
4. 完整候选诊断只在搜索结束后生成胜者一行。数量比较一次扫描已通过前缀的轨迹。opening_nonpositive 仅兼容旧记录。best_rejected 和交互计数只涵盖完整准入子集，跨版本不可直接比较。真实订单 forecasts、预测冻结和成熟处理独立于这些诊断。

## 证据边界

本轮未运行编译、测试、回放或资源基准。未逐条证明全部生产条件的数学必要性，也未完成所有内部学习状态的字段级消费者证明。未因引用少而删除真实反馈、兼容解码或验收统计。保持实盘暂停，编译、回归、恢复、资源与真实学习效果均未验收。

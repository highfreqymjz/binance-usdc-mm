# 学习、执行与统计的静态审计（前一轮快照）

后续公式合并及学习恢复路径变化见[深入审计](DEEP_AUDIT.md)。

本轮以本地 main 工作区开始时的 crates 副本为基线。[逐文件差异](STATIC_CLEANUP_FILES.tsv) 包括同期其他改动。下列次数来自调用路径，不能推算实测延迟。

## 参数与观测

- Learner → candidate_stays → condition_exposure_for → market_law。筛选和发布在同一提交切面复用已检查的候选市场。control/model.rs 的 matches_memory_basis 统一检查记忆基。盘口层数从参数读取。保留证据水位、来源、条件点和覆盖时间校验，换基不能用总秒数替代条件点。
- control/surface/projection.rs 的 Projection 只保存投影依赖的模型参数，避免克隆包含完整条件历史的 MarketLaw。control/surface.rs 仅在同一共享对象上复用失配结果。历史超限时按插入顺序一次清退多条不兼容记录。投影仍有效的行按当前年龄和跨度重新选择，避免用过期顺序淘汰。
- learner/service.rs 的 register 同时累计各候选的折扣权重及导数，aged 只计算所需的权重。identified 共用一次内部概率后验计算信息量和对数似然。两个端点只读有序、不相交的正似然段首尾，缺失时为负无穷。牛顿迭代仍计算舍入界。分组状态由七次遍历收敛到一次。
- learner.rs 的 native_risk → control/reward.rs 的 economic_batch_risk。逐笔检查库存加法，一次产生绝对库存极值和带符号持仓范围。跨零成交不会虚构零库存。相同毫秒成交共用盯市报价定位。

## 执行与统计

- control/execution.rs 的 condition 按订单键范围保留同 ID 且仍存在较旧或相等代次的报告切点。F 条事实、C 个切点的查找从 O(C × F) 降到 O(C log(F + 1))。超过两条事实时按方向和原子价格汇总确认挂量，重复扫全表从 O(F²) 降为 O(F log F)，溢出限制在对应价位。至多两条时保留直接计算。
- filter_counts 同时供状态和资源采样使用。resource_pressure.rs 将同一订单的评估与拒绝基线合为一个索引。filter_totals 仍负责事件前后工作量与 CPU 差。不要用订单数代替事件数。
- private_calibration.rs 单次遍历汇总待成熟标签，两个待定标志可同时计数。预测直方图以写时复制共享。model_lifecycle.rs 仅保留日志涉及的四个累计值作为差分基线，仅桶变化时不再发送全零差分。
- operating_metrics/inputs.rs 一次扫描窗口更新请求峰值和上限信息，未知上限保持缺失。accounting.rs 复用已盯市现金，保留无标记时的独立分支。reporting.rs 从 FIFO 队首读取期初继承量。

## 接口与持久化

删除 Learning.source_cut、单独读取拒绝计数的 filter_refusals 方法、price_residual_law、control_inputs、retire_model_for_replacement、history_error 和 HistoryError。ReplacementMarket::new 仅留在测试配置。实际安装仍经过 InstallModel 和代际校验。economic_batch_risk 的返回类型已变更。仓库外调用方未知。

build.rs 按路径和内容计算 MM_LEARNING_ID，删除 joint/hawkes/history.rs 或改动控制与学习代码都会影响身份。保留 evidence_checkpoint.rs 的精确匹配。保留序列化的 ended_ns 和 opening_inventory_x，避免把删除字段当作无影响的内存清理。未验证旧检查点、永久账本和 WAL 的恢复。

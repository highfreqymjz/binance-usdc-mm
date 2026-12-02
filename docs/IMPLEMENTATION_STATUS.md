# 实现状态与实机证据

## 负责人当前工作（2026-12-02 21:30 UTC，详情见 [#485 评论](https://github.com/highfreqymjz/binance-usdc-mm/issues/485#issuecomment-7359736277)）

- **已部署：** main `a81362cc` / release `28ccfec5…`，实例 `binance-SOLUSDC-live-db2d8a9f`。持仓 0，无挂单，权益 49.747 USDC。
- **今天合并的改动：**
  - #577：锚点报价律平移到全部库存格。
  - #578：只接受能在授权期内回到零库存的策略。
  - #579：Live 直接执行 SMDP 冻结策略的报价，不再逐候选做区间估值。
  - #580：修复检查点兼容。
- **现场结果：** SMDP 多数轮次判定零库存挂单的收益抵不过成交后的库存成本，所以选择 Wait。`live policy` 尚无下单，这一判断未经成交验证（NotVerified）。另有一次 Lightsail CPU 额度耗尽，steal 约 60%，正在恢复。
- **下一步（负责人）：**
  1. 额度恢复后观察实际下单与成交。
  2. 删除 LocalReview 下已不用的旧区间路径。
  3. 把执行律 service_fraction 改为点估计。


## 唯一执行计划（M0–M5，接班时先看）

目标蓝图：[FINAL_SYSTEM_DESIGN §0、K0–K9](FINAL_SYSTEM_DESIGN.md)。蓝图规定算法和连接，状态页不另立公式。起始核对基线 [53756459/#574](https://github.com/highfreqymjz/binance-usdc-mm/commit/5375645980c801cbdc4e43155efbe08a2a767b26)，#574 增加零库存复核律诊断，不证明经济核接管。以下状态不是新一轮实机证明。

| 阶段 | Issue / 范围 | 依赖和交付 | 当前状态 |
|---|---|---|---|
| M0 | #409 K0、K8 基础 | 无；唯一 Book/typed facts、真实时钟、非阻塞预算/持久化；可与 M1 不重叠并行 | 部分实现，未验收 |
| M1 | #407 K1–K4；#409 提供更新接口 | 合格数据 cut；真实条件标记、FIFO/命令、P/r/t、风险与收益，不用区间中点 | 首要阻塞 |
| M2 | #407 K5–K6 | M1；真实参考策略、SMDP、日历/Funding/队列续值，发布一致 | 求解器已有，输入/发布未验收 |
| M3 | #407 K7；#409 K8 执行 | M1+M2+必要 M0；唯一点经济评分、真实 Diff/持久化发送消费者；旧中心排名退出 | 阻塞 |
| M4 | #409 K8 私有学习 | 可在 M1 接口确定后与 M2 并行；M3 后核对校正进入实际选择 | 部分实现，未验收 |
| M5 | #410 K9 | 所有者明确批准最终资本目标及责任；实际全链替代旧字段 | 等待批准/接管 |
| 贯穿 | #411 | 每个新消费者接管即退役旧入口；最后核查恢复/配置/文档 | 未完成 |
| 最终 | #408 | 上述完成、维护者批准 release 后，绑定同版实际验收 | NotVerified |

**当前唯一核心交付：M1。** 负责人先完成真实点经济核，不能继续优化区间中点输出、虚假 exit 或旧评分；M0 无冲突基础修复可并行。M2 只保留已成立的 SMDP 代数和必要数值改进，不把未接通的诊断当完成。禁止为阶段诊断部署未完成的策略。P0 普通合法经营的源码完成与最终资本/现场验收分开。

**进度/决定/意外/结果日志（仅维护活跃项）：** 每次交接填写 base SHA → 实际 commit/PR → 已通过的 K/证据 → 未通过和原因 → 下一条可执行动作及 owner；有改变设计的建议，先列反例、最小修改与维护者批准，不自动改蓝图。当前决定：保留 R3 拓扑/QR-Hawkes/SMDP；不再允许区间中点替代概率或长期值代替有限期；把实际净经济选择作为完成条件。尚未进行新生产代码运行或同版收益验证。


**#577 设计核对（M1–M3）。** 基线 [224811ac](https://github.com/highfreqymjz/binance-usdc-mm/commit/224811acb813298629011c4f36c14cb290749823)。参考报价已改为[从锚点平移并补 Wait 持仓奖励](https://github.com/highfreqymjz/binance-usdc-mm/blob/224811acb813298629011c4f36c14cb290749823/crates/mm-core/src/control/inventory.rs#L4476)。[物化超时或失败的状态保留原动作](https://github.com/highfreqymjz/binance-usdc-mm/blob/224811acb813298629011c4f36c14cb290749823/crates/mm-core/src/control/inventory.rs#L4572)，随后仍使用原求解结果生成价值；[Live 中心值排名](https://github.com/highfreqymjz/binance-usdc-mm/blob/224811acb813298629011c4f36c14cb290749823/crates/mm-core/src/control/select.rs#L1332)仍须接管。M1 下一步提供同切面的路径风险和资源后继，M2/M3 用[排序反例](MATHEMATICAL_ACCEPTANCE.md#从经济核到实际选择)核对选中策略、发布策略与实际分差。现场效果为 NotVerified。

## 当前唯一工作（源码与历史证据）

负责人 Claude/belugaming 按 [#485](https://github.com/highfreqymjz/binance-usdc-mm/issues/485) 统筹。在现有授权下完成普通 Maker 经济控制、真实订单反馈与净财富核账。源代码核对切面为 [1606e222 / #572](https://github.com/highfreqymjz/binance-usdc-mm/commit/1606e22264aa52e2b5fac7e0efb9b56731c5ab56)。最新现场部署身份须另由实际 release、配置和 WAL 切面确认。

| 事项 | 有来源的进展 | 尚缺的证据 |
|---|---|---|
| Trader 与 Watchdog | #487–491 已将学习移入 Trader。#520–522 记录首次 Control 安装、Unknown 与租约失败。[后续现场记录](https://github.com/highfreqymjz/binance-usdc-mm/issues/485#issuecomment-7355108692)报告 #563 后于 18:37 UTC 恢复，安装约 100 ms。 | 同版持续续租、正常决策及完整尾延迟。 |
| 库存与报价 | [最终设计 §16](FINAL_SYSTEM_DESIGN.md#16-库存相对价值的接管路径)记录负责人选定的点复核律、相对库存价值及工作订单增量。#567 撤回将 CPU steal 等同内存压力的改动。 | 同一切面的服务/成交与 Mark 点预测、转移核、排名和真实经济结果。 |
| 自身订单反馈 | [PR #564](https://github.com/highfreqymjz/binance-usdc-mm/pull/564) 提交了部分执行增量、冻结预测和成熟标签的迁移。其代码与文档按该 PR 的实际合并状态追踪。 | 校正进入选择前的经济评分、同样本前瞻误差与后续实际净财富。 |
| 资本与最终验收 | 当前保护沿用已签署授权。[#410](https://github.com/highfreqymjz/binance-usdc-mm/issues/410) 跟踪最终资本责任的批准与接管。 | [#408](https://github.com/highfreqymjz/binance-usdc-mm/issues/408) 的同版账户、订单、净财富、长期资源与恢复证据。 |

数学审计在 [5a055557](https://github.com/highfreqymjz/binance-usdc-mm/commit/5a055557fafef06302ac786b1153ef168f366fb4) 定位到四个实际消费者：[Hawkes 已限制非负并校验支配核](https://github.com/highfreqymjz/binance-usdc-mm/blob/5a055557fafef06302ac786b1153ef168f366fb4/crates/mm-core/src/joint/hawkes.rs#L219)、[执行律仍给出服务比例区间](https://github.com/highfreqymjz/binance-usdc-mm/blob/5a055557fafef06302ac786b1153ef168f366fb4/crates/exchange-connectors/src/model_lifecycle/learner.rs#L700)、[复核前缀产出联合矩包络](https://github.com/highfreqymjz/binance-usdc-mm/blob/5a055557fafef06302ac786b1153ef168f366fb4/crates/mm-core/src/control/kernel.rs#L1690)、[普通候选仍按粗区间中心或中点排序](https://github.com/highfreqymjz/binance-usdc-mm/blob/5a055557fafef06302ac786b1153ef168f366fb4/crates/mm-core/src/control/select.rs#L1332)。[工作单收益](https://github.com/highfreqymjz/binance-usdc-mm/blob/5a055557fafef06302ac786b1153ef168f366fb4/crates/mm-core/src/control/resting.rs#L990)消费公共成交后 Mark 或无条件回退。[在线参数更新](https://github.com/highfreqymjz/binance-usdc-mm/blob/5a055557fafef06302ac786b1153ef168f366fb4/crates/mm-core/src/joint/online.rs#L575)对激励逐坐标夹紧再按稳定域回溯。文档中的点估计、同一曝光的私有校正与经济排序仍待接管，独立数值核对见[数学验收](MATHEMATICAL_ACCEPTANCE.md)。

**#569 已接入参考策略求解。** [evaluate / improve](https://github.com/highfreqymjz/binance-usdc-mm/blob/7b1416335b0f5a312893c9750872c88eb99fd48b/crates/mm-core/src/control/smdp.rs#L158) 实现锚点双 RHS、gain/bias、残差和策略改进。有限、可归一的输出仅证明算术可执行。当前有四个经济输入/发布缺口：

- [point_review_law](https://github.com/highfreqymjz/binance-usdc-mm/blob/7b1416335b0f5a312893c9750872c88eb99fd48b/crates/mm-core/src/control/inventory.rs#L4231) 取各行和 FIFO 概率区间中点后归一，部分未知成交范围直接取中间整数。归一化可移出原区间。例：四行中第一行固定 0.1，余三行均在 [0,0.9]，中点归一得到第一行 2/29。需从同一联合条件律直接输出概率、净奖励和持时，包络另存。
- [exit 动作](https://github.com/highfreqymjz/binance-usdc-mm/blob/7b1416335b0f5a312893c9750872c88eb99fd48b/crates/mm-core/src/control/inventory.rs#L4407) 把非零仓位确定转到零，持时沿用 incumbent。必须逐分支验证真实授权、成交、剩余义务和时间；动作集合中存在 exit 不能证明改进后的每个策略单链。[改进循环](https://github.com/highfreqymjz/binance-usdc-mm/blob/7b1416335b0f5a312893c9750872c88eb99fd48b/crates/mm-core/src/control/smdp.rs#L249) 在候选评估出错时回退并停止，须区分经济可达性、数值故障，以及最终只评估过的策略。核对策略发布与实际动作一致，当前 policy 选 exit 时 [quote 映射](https://github.com/highfreqymjz/binance-usdc-mm/blob/7b1416335b0f5a312893c9750872c88eb99fd48b/crates/mm-core/src/control/inventory.rs#L4463) 走跳过分支。
- [smdp_values](https://github.com/highfreqymjz/binance-usdc-mm/blob/7b1416335b0f5a312893c9750872c88eb99fd48b/crates/mm-core/src/control/inventory.rs#L4334) 对正剩余时间计算 gain × time + bias，并按起始库存下标加 Funding，端点 0 单列 disposal。此代理不足以证明期限内真实 $q_{fund}$ 现金或临界时行动排序。须把终端、结算时实际库存及途中动作放回同一有限期核。
- [带宽测量](https://github.com/highfreqymjz/binance-usdc-mm/blob/7b1416335b0f5a312893c9750872c88eb99fd48b/crates/mm-core/src/control/smdp.rs#L164) 在去掉锚行、锚列前遍历全部边，exit→锚的长跳仍扩大存储。先在实际约化矩阵上测带宽、再核验真宽跳、条件性和 P99。633 个状态、锚在中心、仅余对角且各非锚行都有直达锚的转移时，现行带状存储按 632×633 分配，而约化阵只有 632 个对角元。该数是数组元素计数，未测主机时延。

#571 增加分段计时。[#572](https://github.com/highfreqymjz/binance-usdc-mm/pull/572) 改为从近盘口开始，按剩余库存状态分配扫描时间。参考策略只比较预算内实际生成的候选；报告覆盖时区分进入扫描的库存状态和该状态已完成的报价页。[动作排序反例](MATHEMATICAL_ACCEPTANCE.md#569-至-572-的动作排序反例)给出概率中点、退出余仓和有限期限三种情形下可复算的符号翻转。

下一步按 [#407](https://github.com/highfreqymjz/binance-usdc-mm/issues/407) 和 [#409](https://github.com/highfreqymjz/binance-usdc-mm/issues/409) 接通共享点复核律、库存与工作订单续值及候选评分。在 [#408](https://github.com/highfreqymjz/binance-usdc-mm/issues/408) 绑定实际发布与证据窗。识别期的订单、单次安装和合成数值速度各自保留原证据范围。

[迁移前原文](https://github.com/highfreqymjz/binance-usdc-mm/blob/2abe1eca74b6d9f15c234cbac46cb8f8e6db6ccf/docs/IMPLEMENTATION_STATUS.md)保存逐次源码、运行和研究记录。日期化原始记录在 [evidence](evidence/) 和 [research](research/)。

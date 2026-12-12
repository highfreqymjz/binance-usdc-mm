# R4 发布与测试合同复核

本次只做源码审查和编译。下表是历史失败路径的静态归类，未复跑。不得据此签发上线结论。

## 共用前置条件

exchange-connectors 的 engine_rig::quoting_rig_configured 先设置经营截止 600 s、处置截止 900 s、双边市场、存款 10000、空仓核账、逐仓账户、Funding 历史和模型，再由 solve_quoting_release 调用 local_continuation_from_facts。求解使用 for_review 的真实资源约束。各用例不直接指定旧参考策略。清算费由合约 fixture 提供。测试中模拟的规则只适用于该合约。

以下均保留。若在这一公共阶段耗尽预算，首先归入生成元与发布问题。仅凭共同入口不能确认每项都在同一行超时，尤其是 refresh 的第二次求解。不得延长超时、跳过发布或将 Unknown 当成 Keep 以满足断言。

|文件与场景名|必须保留的独立检查|超时归因时应区分的阶段|
|---|---|---|
|binance_account / late-fee|费用未齐拒绝新增风险|初次发布与成交后门控|
|binance_account / protocol-post|GTX 两种传输的身份和回执一致|初次发布与发送|
|binance_account / protocol-amend|改单代际与回执一致|初次发布与旧单确认|
|binance_account / protocol-fee|WS 确认后迟到费用门控|初次发布与费用补录|
|binance_account / protocol-route|经济撤单与保护撤单路由|初次发布与撤单|
|binance_account / protocol-identity|只登记匹配的订单且仅一次|初次发布与核账|
|engine_rig / windows|请求窗口不可读时 Unknown|主动设置的异常只应影响发送决策|
|engine_rig / two-sided|正净优势产生双边真实意图|发布覆盖与联合排序|
|engine_rig / partial|部分成交只入账一次，后补费用|初次发布与成交后重估|
|engine_rig / in-flight|双边在途不能重复提交|初次发布与第二次决策|
|engine_rig / classes|不同经济责任分别估值|发布行投影与读表|
|engine_rig / terminal|截止后只处置自身责任|经营段与处置段|
|engine_rig / refresh|只有变化得到约束才复用|首次求解与后续刷新|
|model_lifecycle/learner / window-jump|跨跳变库存的自融资财富与风险|发布与学习窗口结算|
|model_lifecycle/learner / in-flight-level|自身在途档位不得进入公共统计|发布与样本过滤|

不恢复 WealthKey、财富网格插值、Schur、居中传播或固定风控参数。物理行数仅在显式有限图中有确定含义。生产发布以责任、价值区间、可执行性为准。累计矩交叉项、部分成交补单、恢复、WS 责任与核账仍是有效合同。

## 五个历史长耗时路径

合并说明未逐项给出 SIGKILL 的进程记录。以下是历史排查对象，不能确认与跳过名单一一对应。信号来源需要操作系统终止记录或作业超时记录才能判定。

* forecast 的 the_count_freezes_and_x_runs_to_the_endpoint 与 two_orders_share_one_joint_count_law 使用可无限上移的合成价格和无实际约束的工作量。改为只发生一次的独立价格跳变，同时保留计数联合律及截止后价格断言。
* kernel::phases 的 the_phase_family_is_nested_down_to_one_breakpoint 与 unanswered_posterior_matches_the_matrix_exponential 依赖相对尾差。右截点外沿用常数尾界可能永远达不到相对精度。按后续 Poisson 质量比的几何界收缩，保留矩阵指数与嵌套断言。
* joint::fitting 的 fit_reads_every_covered_event_and_reports_its_poisson_rates 在搜索中重复执行稳定性证明。二阶情形先验证正向量的不等式，无法证明时仍走通用路径。该改动减少重复计算，尚不能证明历史终止原因。

## 正机会的解析对照

finite_commitment_preserves_a_profitable_round_trip 中，两侧各有一次独立成交机会，单位强度、时长 1。令 p = 1 − exp(−1)。双成交净增至少 1.79，单成交退出净损至多 0.22，均不成交财富不变。初始财富 10000 时，期望对数增长下界为

    p² ln(1 + 1.79/10000) + 2p(1−p) ln(1 − 0.22/10000) > 0

这只证明该有限承诺场景存在正机会。未来反复补单与重新排队的投资价值已从参考策略中移除。实际 Trader 的后续重估仍须独立验证，尤其是完整发布、双边下单与部分成交后的补单。

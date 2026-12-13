# Binance USDⓈ-M 加密资产永续高频做市 — v1.0

单品种，每侧最多一张普通 Maker 单，单 Trader/Core 唯一权威写者，加上独立 Watchdog。价值链如下：

1. 真实条件事件：QR-Hawkes、FIFO 队列信念、成交条件价格响应、命令竞争与资本。
2. 用这些事件构造条件联合稀疏生成元。
3. 有限承诺参考策略、库存吸收续值（当前完整生成元，低维未证）与授权处置下的累计现金矩价值发布。
4. 前台在共同真实财富上读取对数价值区间，B=Q̂(a)−Q̂(a₀)−ε_a−ε_{a₀}，联合价量搜索及完整候选认证。
5. 权威 Diff → 复验 → durable Attempt → ws-fapi 发送。
6. 真实反馈回到 Trader 内在线校准。

普通交易执行走长连接 USDⓈ-M ws-fapi；行情和私有事实优先最快的官方等价流；必要的初始化、历史核账和独立保护仍用 REST。设计文件不授权部署或发单。

- [数学与算法规范](docs/FINAL_SYSTEM_DESIGN.md) · [基础设施不变量](docs/SYSTEM_INVARIANTS.md) · [实施现状、发布阻塞与 v1.x 后续优化](docs/IMPLEMENTATION_STATUS.md)
- [部署](deploy/README.md) · [运行和恢复](docs/OPERATIONS.md) · [Agent 规则](AGENTS.md)
- [当前交接与总任务 #406](https://github.com/highfreqymjz/binance-usdc-mm/issues/406) · [实盘生产验收 #408](https://github.com/highfreqymjz/binance-usdc-mm/issues/408) · [工程与 RSI #409](https://github.com/highfreqymjz/binance-usdc-mm/issues/409)

维护顺序：真实启动/数据/吞吐并行 §4.4 A0 普查与必要 A1–A10 精确/有证优化 → 首份及连续价值发布 → 合法正机会的实际订单链 → 成交后补单与反馈 → 证据驱动的递归改进（[RSI 合同](docs/FINAL_SYSTEM_DESIGN.md#64-recursive-self-improvementrsi--持续经营与可检验改进)，见 §6.4）。同一模型持续递归更新参数，适用 Model+Value 原子交付；不重新引入固定策略阈值或模型 TTL，不添加独立 Learner、回测或研究前置门。当前完整实盘资格和经营效果尚未验证，见实施现状。

历史设计通过 Git 追溯，不作为生产备选实现。真实账务、授权及未决责任保留。

维护准入遵循 [最终规范 §6.1.1](docs/FINAL_SYSTEM_DESIGN.md)：只保留实际交易、经济与权威安全依赖，删除无效全局门及重复防御；不强制发单或弱化真实资金/订单责任。

# 项目协作规则：最终设计是唯一目标

**必须首先阅读 [FINAL_SYSTEM_DESIGN.md](docs/FINAL_SYSTEM_DESIGN.md)**。目标、数学、授权、安全、经济和部署以此为唯一规范；[IMPLEMENTATION_STATUS.md](docs/IMPLEMENTATION_STATUS.md) 只描述代码现状和缺口，[OPERATIONS.md](docs/OPERATIONS.md) 只记录实际运行步骤。旧 issue/PR、测试夹具或过渡源代码不能覆盖最终规范。

## 唯一完整产品边界（不允许阶段性降级）

- 目标 Rust workspace **恰好两个 crate**：`mm-core` 负责唯一 canonical 状态、QR-Hawkes、Joint Bayesian、QVI、联合报价、风险、账务、WAL/FSM/恢复；`exchange-connectors` 负责 Binance 实际 WS/REST/私有数据、账户/规则/手续费、传输、部署和独立保护。整个 `mm-sim` 及其回放、模拟、Oracle 和假盈利工具必须退出。
- 只有 **Shadow Run**（真实 Binance 数据、无下单权限、模型不合格则 `ModelUnavailable`）和 **Real Run**（相同 Core，真实账户/订单执行，资金及退出委托单独批准）。Recorder、Query、Stop、Warmup、Watchdog 不是额外策略模式。
- 唯一事件时间 Bayes-adaptive semi-Markov Bellman/QVI 在真实账户资本、尾损与学习授权约束下最大化**期望可清算净财富**；对双侧全部价格/数量/层数、订单管理/复核、库存作同一次联合决策。成交量仅作真实 KPI。保留 QR-Marked Hawkes 作为市场模型并以真实统计检验资格；隐状态数量和特定 HawkesMark/Queue 字段不作硬性准入，空模型依然不合格。禁止固定 spread/TTL、独立库存/成交量控制器、假自有 Fill fallback。
- **凡 Binance 可权威提供的动态事实必须直接从真实官方 API 或私有流获取**：真实 Maker/Taker、资金费、合约/订单规则、限额、资金、持仓、订单和公开行情。必须带来源、有效期与失效动作；API 不提供的队列位置、未来成交和实际生效时间需真实证据模型估计并标未知，不能硬编码。
- Real 必需 dead-man、fenced watchdog、主动撤销全部适用订单类型、真实订单/仓位核账、WAL durable-before-send、UNKNOWN 和必要 reduceOnly 退出。进程退出或 Cancel 请求发出不等于真实零残单；未核对必须写 `Unclean`。
- 同一 b(Z,Θ) 联合信念需要全部可得多档市场、真实自身订单未成交/部分成交/取消竞态、费用与成熟后价格反馈；模型参数受控持续学习，新的模型/后验/净财富继续价值必须有前瞻校准与误差资格并原子一致发布。没有自身真实订单时 Shadow 不许假造学习样本；真实学习实验只可按用户另行明确批准的资金/损失/退出预算进行。
- 正常完整 Debug 默认滚动 60 秒（可配置 30–60 秒）；真实订单/费用/风险 WAL、长期自身订单学习证据与 Incident Bundle **分别保留**。分段记录 receive、book、belief、QVI、proposal、durable、send、ACK、实际订单状态与尾延迟。
- **不新增 CI、GitHub Actions、Dependabot、测试框架、模拟交易所、虚拟 Fill/账户、策略 Backtest、独立 Replay/数值 Oracle/Fault Harness。** Mathematica 只处理尚未证明的核心数学命题；不能删除真实资金所必需的 Core 安全不变量或 WAL 恢复。

## 实施与验收规则

1. 从最新 `main` 出发，先核对真实调用图、现有 PR、目标设计 §17 和真实运行证据。所有工作都从[唯一总控 Issue #107](https://github.com/highfreqymjz/binance-usdc-mm/issues/107) 的子任务开展，避免重复 roadmap。
2. 所有子 Issue 属于**同一个完整交付**，不按 P0–P5 或第一版/第二版开发可上线降级产品；可以按代码 owner 并行工作，最终代码、统计学习、QVI、真实执行、保护、部署和经济证据同时按 §16 验收。Issue 必须写清设计条款、修改和删除的确切路径、输入输出和所有权、前置依赖、失效语义与完成判据。修改共享 Core/Connector 接口须审查双方调用；先迁移真实必需能力，再删除旧包，不保留永久兼容壳。
3. 一个任务一个短生命周期 PR；不得合并过时分支、覆盖其他贡献者工作、以 CI 通过或新增测试数量替代交付。**不运行 CI**；只在目标 Linux 按改动风险手动检查真实 Shadow、必要账务/数值不变量、保护和恢复，保存命令、环境、代码/模型 SHA、结果及未验证项。
4. 数学公式的适用条件、实际参数的统计识别、生产 Rust 实现的安全正确性和真实账户的经济表现必须分别记录。源码存在≠已完成，Shadow≠实盘 Fill，ACK≠交易所订单终态，停止进程≠零挂单或零仓位。
5. **真实交易绝不由 Issue、合并、Shadow 成功或自动脚本授权。** 账户、交易对、动作、资本/敞口、最大可接受损失和退出政策必须由用户额外明确批准；禁止规避地区和交易所访问限制。
6. 目标变更先修改最终设计，再同步 Issue、实现状态、操作说明和代码。只有对应源码/真实证据齐全才可关闭任务；未知记录 `NotVerified` 而非填零。

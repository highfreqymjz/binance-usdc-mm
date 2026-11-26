# 源码迁移及清理清单

以[最终设计](FINAL_SYSTEM_DESIGN.md)为唯一数学合同。此表描述迁移目标，不表示所有条目已实现。先接通新生产消费者并保留可恢复义务，再删除旧实现、配置、帮助、安装和验收入口；不维护两套生产模型。

| 源码范围 | 保留 / 迁移 / 删除边界 |
|---|---|
| joint/hawkes.rs、joint/online.rs | 保留指数记忆、解析积分、稳定性、平方根增量估计；改为观测通道/批次、协变量分段与正确统计资格；删除常规全窗口重拟合消费者 |
| joint/market.rs、belief_qvi/commands.rs | 保留动态 FIFO、命令身份与优先权；接通条件有效服务、撤单及延迟桥接 |
| joint/belief_qvi.rs、posterior.rs、continuous_receipt.rs、unnotified.rs | 移除公共隐藏物理历史、匿名公共 cohort 组合和逐数量格完整后继在实时过滤中的依赖；保留自身执行联合状态、必要迟到通知、条件财富与风险敏感测度 |
| joint/belief_qvi/evolution.rs、cme_fsp.rs、birth_clock.rs、outcome.rs | 保留有证明且仍被生产消费的局部首达/时钟/投影原语；移除全公共市场通用峰值均匀化 |
| joint/belief_qvi/projection.rs | 分离真实遗漏、双侧近似、状态/时间误差及观测条件化；禁止 TV 混入 FSP escape |
| joint/generated.rs、parametric.rs、compile.rs | 取消全执行模式预生成和完整 Catalog 依赖；动态合法动作、共享市场参数和条件执行上下文 |
| joint/wealth.rs、qvi_runtime/window/utility.rs、continuation_bound、disposal_bound | 保留整数账务和 CARA；接入有效尾部、风险敏感信息状态、完整续策及区间价值；不以当前 Mark 冒充处置终值 |
| joint/qvi_runtime、action_domain、actions、risk、engine | 动态订单数量/价格/档数/复核，保留真实硬风险及 reduce-only；移除固定策略菜单、固定穿价、经验 TTL、同步重型 QVI 和完整前沿现场编译 |
| exchange-connectors session / model_lifecycle | Shadow 与 Real 共用异步经济入口，兼容增量参数/策略发布；移除重复构建与历史窗口拟合主路径 |
| 持久状态、部署、CLI | 原子当前状态、未决发送意图、账务去重、统计水位及真实待成熟标签；正式首次配置、单 ELF 增量发布、权限隔离；移除样例、虚拟成交、模拟市场、策略回测、常规历史回放、独立离线模型入口和无生产消费者的包装 |

真实盘口、私有事实、订单 FSM、整数账务、请求限额、资金规则、授权、发送前持久化、watchdog、核账、真实学习成果和审计记录不得误删。历史恢复调用只在原子状态及核账路径接管后删除；不得删仍用于恢复的 WAL。有限真实输入截面的独立数学对照不构成生产 replay。具体状态不得由此清单推断，见[实现状态](IMPLEMENTATION_STATUS.md)及当前代码。

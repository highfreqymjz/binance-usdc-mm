# Binance USDC 永续 Maker 优先 做市系统

下文描述最终设计。当前生产代码已接入的部分和六个阶段的遗留项见[实现状态](docs/IMPLEMENTATION_STATUS.md)。

单合约、小型价格接受者。每笔报价的价格、手数、档位与复核时间由当前账户资源、联合 FIFO 成交分布和终点净权益效用共同决定。持仓时同一模型比较继续持有、Maker 退出和 reduce-only Taker 减仓，主动成交只允许缩小现有仓位。Trader 处理实时事实和发送，Learner 异步更新模型与策略。系统设计不依赖历史回放。

| 阅读目的 | 文档 |
|---|---|
| 最终交易行为与经济目标 | [最终方案](docs/FINAL_SYSTEM_DESIGN.md) |
| 删除的功能、调用者和保留的安全原语 | [删除清单](docs/CLEANUP_AND_MIGRATION.md) |
| 进程边界与授权输入 | [双核合同](docs/DUAL_CORE_IMPLEMENTATION_PLAN.md)、[配置来源](docs/CONFIG_AND_EVIDENCE_TRUTH.md) |
| 运行、发布与恢复 | [运行手册](docs/OPERATIONS.md)、[部署](deploy/README.md) |
| 最终验收与当前证据 | [验收](docs/MATHEMATICAL_ACCEPTANCE.md)、[状态](docs/IMPLEMENTATION_STATUS.md) |

系统从实时行情启动预热，Trader 持续交易和更新信念，Learner 持续在线校准 Hawkes、队列、真实自身订单 Fill–Markout–Exit 与执行延迟，并异步更新局部效用策略。保留真实历史订单的增量统计、持久模型及待成熟标签；重启按有效证据重新预热。不依赖历史回放不等于不学习历史真实订单。公开 Shadow 不发送，Real 的初始真实识别须独立授权。

Rust 工作区沿用 mm-core 和 exchange-connectors。目标机实测与 Real 授权分别记录。

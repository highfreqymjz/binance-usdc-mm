# Binance USDⓈ-M 加密资产永续高频做市 — v1.0

单品种，每侧最多一张普通 Maker 单，单 Trader/Core 唯一权威写者，加上独立 Watchdog。以下为目标，尚未生产验证。

交易运行目标为 GNU Linux（x86_64、aarch64）。其他系统可用发布脚本交叉构建 Linux 目标，交易进程依赖 Linux 的资源观测、CPU 亲和性与进程身份接口。

1. 真实条件事件：QR-Hawkes、FIFO 队列信念、成交条件价格响应、命令竞争与资本。
2. 同一市场起点冻结特征、排队服务和释放时间，成熟后递推更新。
3. 服务断点与双侧联合提案经逐路径现金、库存释放和误差扣减，与当前责任继续持有比较。
4. 只允许经复验的正改善增加风险，独立保护撤单保留原单责任直到确认。
5. 权威 Diff → 复验 → durable Attempt → ws-fapi 发送。
6. 真实反馈回到 Trader 内在线校准。

普通交易执行走长连接 USDⓈ-M ws-fapi；行情和私有事实优先最快的官方等价流；必要的初始化、历史核账和独立保护仍用 REST。设计文件不授权部署或发单。

- [数学与算法规范](docs/FINAL_SYSTEM_DESIGN.md) · [基础设施不变量](docs/SYSTEM_INVARIANTS.md) · [源码变更与验收状态](docs/IMPLEMENTATION_STATUS.md)
- [部署](deploy/README.md) · [运行和恢复](docs/OPERATIONS.md) · [Agent 规则](AGENTS.md)
- [当前交接与总任务 #406](https://github.com/highfreqymjz/binance-usdc-mm/issues/406) · [实盘生产验收 #408](https://github.com/highfreqymjz/binance-usdc-mm/issues/408) · [工程与 RSI #409](https://github.com/highfreqymjz/binance-usdc-mm/issues/409)

[高频成交额与学习](docs/HFT_VOLUME.md)。按[实现合同](docs/QUOTE_IMPLEMENTATION.md)核对。

历史设计通过 Git 追溯，不作为生产备选实现。真实账务、授权及未决责任保留。

维护准入遵循 [最终规范](docs/FINAL_SYSTEM_DESIGN.md)：只保留实际交易、经济与权威安全依赖，删除无效全局门及重复防御；不强制发单或弱化真实资金/订单责任。

[生产调用链](docs/CALL_PATHS.md) 覆盖启动、学习、决策、执行、恢复与运维入口。

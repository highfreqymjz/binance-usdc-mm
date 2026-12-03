# Binance USDⓈ-M 线性永续做市系统

R3 面向单品种、每侧最多一张普通 Maker 单。唯一 Trader/Core 以加性净经济目标和有限期续值比较合法动作，存在完整正优势时提供流动性并及时补单。Marked QR-Hawkes、条件价格响应、FIFO、共享价量曲面、后台参考和最小执行校准服务于同一决策。Watchdog 独立负责保护和接管。

- [最终生产设计（唯一数学、行为、配置与验收合同）](docs/FINAL_SYSTEM_DESIGN.md)
- [当前实施交接（仅进度）](docs/IMPLEMENTATION_STATUS.md)；[#406–411 任务入口](https://github.com/highfreqymjz/binance-usdc-mm/issues/406)；[#485 负责人协调](https://github.com/highfreqymjz/binance-usdc-mm/issues/485)
- [AGENTS](AGENTS.md)；[部署](deploy/README.md)；[运行与恢复](docs/OPERATIONS.md)：仅工作及操作指引，不另立经济合同。

历史研究和证据只通过 Git 历史或 Issue 回执追溯。不得从历史资料恢复旧生产算法。

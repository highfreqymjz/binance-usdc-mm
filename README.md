# Binance USDⓈ-M 线性永续做市系统

R4：单品种、每侧最多一张普通 Maker 单。唯一 Trader/Core 以同一加性净经济目标连续比较 Wait/Keep/Post/Cancel/Amend 与真实联合价量；Marked QR-Hawkes、条件成交后响应、FIFO、延迟与路径经济核提供预测。后台唯一约化 Markov Reward 参考（共同时间边界、仿射传播），前台唯一 One-step Rollout，真实成交后立即重评与最小在线校准。Watchdog 独立保护及围栏接管。R4 当前尚未完成验收。

- [最终生产设计（唯一数学、行为、配置及验收合同）](docs/FINAL_SYSTEM_DESIGN.md)
- [当前实施状态](docs/IMPLEMENTATION_STATUS.md) · [总合同 #406](https://github.com/highfreqymjz/binance-usdc-mm/issues/406) · [协调 #485](https://github.com/highfreqymjz/binance-usdc-mm/issues/485)
- [Agent 执行](AGENTS.md) · [部署](deploy/README.md) · [运行与恢复](docs/OPERATIONS.md)

历史数学合同不再作为任务，旧算法随正确接管退役。历史证据由 Git 追溯，实际授权和未决责任不得丢失。设计更新不授权部署。

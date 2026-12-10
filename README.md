# Binance USDⓈ-M 加密资产永续高频做市

R4：单品种，每侧一张普通 Maker，单 Trader/Core + 独立 Watchdog。真实条件事件、FIFO、成交条件价格、命令竞争及资本 → 条件流量联合稀疏生成元 → 中心化增量均匀化反应式价值表 → 前台查表 B=A−ε 与默认联合直接枚举 → 权威 Diff/复验/durable Attempt/Send → 真实反馈。无需 Lead-Lag、Special Funding 预测、固定 H 决策、事件树或稠密矩阵幂。当前直接按 A0→A5/A6→A1→A2→A3→A6/A4→#411→#408 完整生产接管；不设置独立统计或容量研究前置任务，实际经济/资源验证在对应生产模块与验收内完成。设计不授权部署。

- [最终数学与算法](docs/FINAL_SYSTEM_DESIGN.md) · [基础设施不变量](docs/SYSTEM_INVARIANTS.md) · [实施状态与验收](docs/IMPLEMENTATION_STATUS.md)
- [Agent 执行](AGENTS.md) · [总合同 #406](https://github.com/highfreqymjz/binance-usdc-mm/issues/406) · [协调 #485](https://github.com/highfreqymjz/binance-usdc-mm/issues/485)
- [部署](deploy/README.md) · [运行和恢复](docs/OPERATIONS.md)

历史合同通过 Git 追溯，不是生产备选实现；真实账务、授权及未决责任保留。

普通交易执行最终采用长连接 USDⓈ-M ws-fapi；行情及私有事实优先最快官方等价流，必要初始化/历史核账/独立保护 REST 保留。详见最终规范收尾；报价精确断点与增量价值仅在证明/验证条件成立时启用。

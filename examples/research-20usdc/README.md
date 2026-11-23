# 20 USDC 研究范围（BTCUSDC，不发单 Shadow）

操作者于 2026-11-23 声明的研究范围，用于让完整生命周期在真实行情上求值。不是账户授权，不含凭据，不发单。

| 量 | 值 | 来源 |
|---|---|---|
| 研究资金 | 20 USDC（`capital_product_atoms` 200000，货币 4 位小数） | 操作者声明 |
| 受保护资金 | 0 | 操作者声明 |
| 最大亏损 | 10 USDC（`maximum_loss_product_atoms` 100000） | 暂定为资金的一半，真实发单前须由操作者确认 |
| 最大持仓 | 1 手 = 0.001 BTC（`max_absolute_quantity_atoms` 1） | 由资金推出，见下 |
| 费率 | Maker 2 bp、Taker 5 bp（`--maker-fee-millibp 2000 --taker-fee-millibp 5000`） | 声明的保守假设，不是账户费率；真实账户须用 `GET /fapi/v1/commissionRate` |
| 截止 T | 每轮在下一次资金费结算之前 | 生成配置时给出 |
| Reduce 律 | 声明的先验 | `docs/evidence/2026-11-23-declared-reduce-prior.md` |
| 构建等待 | `builder_seconds` 3600 | 东京 2 vCPU 主机上完整构建超过 5 分钟（默认等待）；等待在 Trader 的拟合线程上，不占单写者 |

持仓的推导（2026-11-23 04:28 UTC 的官方规则与标记价）：最小数量 0.001 BTC，最小名义金额 50 USDC，标记价 61 195.0，一手名义金额 61.2 USDC；配置的初始保证金 1/10，一手保证金 6.12 USDC。亏损 10 USDC 之后剩 10 USDC，只够一手的保证金与退出准备金，所以最大持仓是一手。模型的订单数量由 `sizing` 从资金推出，不写固定手数表。

文件：`binance-shadow.json` 是 `examples/binance-shadow.json` 改了 `core.mandate` 与 `core.initial_cash`；`model-lifecycle.json` 是 `examples/model-lifecycle.json` 加了 `joint.reduce`。用法见 `docs/OPERATIONS.md` 3a。

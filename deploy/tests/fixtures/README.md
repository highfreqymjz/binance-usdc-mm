# deploy/tests 的 fixture 来源

- `kraken-instruments.json`：Kraken Futures 公开接口 `GET https://futures.kraken.com/derivatives/api/v3/instruments` 的真实响应，2026-11-12T02:03:41Z（UTC）抓取一次（HTTP 200，219 个合约）。裁剪方式：只留 PF_XBTUSD、PF_LINKUSD、PF_ZECUSD 三个合约，每个合约只留 `symbol type tickSize contractSize tradeable maxPositionSize openingDate contractValueTradePrecision postOnly suspended base quote pair isExpired` 这些字段；删掉的是保证金档位、平台列表等与合约网格无关的字段。数值原样保留。合约规则交易所随时可能改，这只是那一刻的快照。
- Binance：没有在这里另存。测试直接读 `crates/exchange-connectors/tests/fixtures/binance/exchangeInfo.json`（官方文档示例原文，来源见那个目录的 README）。文档示例是 BLZUSDT，测试在内存里把 `symbol`/`pair` 换成 BTCUSDC、`quoteAsset`/`marginAsset` 换成 USDC，其余字段不动；这样改是因为本系统只接受 USDC 永续。**这是文档示例，不是实网数据。**
- 拒绝类测试（停牌、非交易状态、数值不可精确表示等）都是测试在内存里改出来的，不对应真实响应。
- `mm-report` 的测试用的运行目录完全是测试手工构造的，字段格式取自 `crates/exchange-connectors/src/runlog.rs` 和 `alerts.rs`。

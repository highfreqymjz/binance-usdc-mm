> **Historical test-only provenance, not runtime configuration or API truth.** All fixtures described below are synthetic/altered documentation examples. They are not calibration samples, current Binance rules or live account evidence. Remove these deployment test fixtures with their legacy code callers under [final design](../../../docs/FINAL_SYSTEM_DESIGN.md) §17; never use them to enable Real.

# deploy/tests 的 fixture 来源

- Binance：没有在这里另存。测试直接读 `crates/exchange-connectors/tests/fixtures/binance/exchangeInfo.json`（官方文档示例原文，来源见那个目录的 README）。文档示例是 BLZUSDT，测试在内存里把 `symbol`/`pair` 换成 BTCUSDC、`quoteAsset`/`marginAsset` 换成 USDC，其余字段不动；这样改是因为本系统只接受 USDC 永续。**这是文档示例，不是实网数据。**
- 拒绝类测试（停牌、非交易状态、数值不可精确表示等）都是测试在内存里改出来的，不对应真实响应。
- `mm-report` 的测试用的运行目录完全是测试手工构造的，字段格式取自 `crates/exchange-connectors/src/runlog.rs` 和 `alerts.rs`。

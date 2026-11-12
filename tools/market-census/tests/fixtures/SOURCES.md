# Fixture sources

## binance/ — official documentation response examples (NOT live responses)

**未经实网验证。** These files are the response examples of the Binance USDⓈ-M Futures
Market Data REST API documentation, not data received from fapi.binance.com. No request to
any Binance API host was made while writing or testing this tool.

| file | endpoint | documentation |
|---|---|---|
| aggTrades.json | GET /fapi/v1/aggTrades | https://developers.binance.com/docs/derivatives/usds-margined-futures/market-data/rest-api/Compressed-Aggregate-Trades-List |
| bookTicker.json | GET /fapi/v1/ticker/bookTicker (single symbol) | https://developers.binance.com/docs/derivatives/usds-margined-futures/market-data/rest-api/Symbol-Order-Book-Ticker |
| premiumIndex.json | GET /fapi/v1/premiumIndex (single symbol) | https://developers.binance.com/docs/derivatives/usds-margined-futures/market-data/rest-api/Mark-Price |
| exchangeInfo.json | GET /fapi/v1/exchangeInfo | https://developers.binance.com/docs/derivatives/usds-margined-futures/market-data/rest-api/Exchange-Information |

How the text was obtained (2026-11-11):

* developers.binance.com now redirects these URLs to
  `/en/docs/catalog/core-trading-derivatives-trading-usd-s-m-futures/api/rest-api/market-data`,
  which answered a plain HTTP client with an AWS WAF JavaScript challenge (HTTP 202,
  `x-amzn-waf-action: challenge`). The challenge was not bypassed. A summarising fetch of
  the same pages confirmed the endpoint weights and notes quoted in
  `venues/binance_usdm.py`, but does not return example JSON verbatim.
* The example JSON was therefore copied from Binance's official connector repository,
  whose unit tests embed the documentation examples:
  `github.com/binance/binance-connector-js` @ `e185a015dc3eae6225e9525f6f928422ff794d0c`,
  `clients/derivatives-trading-usds-futures/tests/unit/rest-api/MarketDataApiTest.test.ts`
  (`compressedAggregateTradesList()` line 512, `exchangeInformation()` line 739,
  `markPrice()` line 1264, `symbolOrderBookTicker()` line 2343), converted from the JS object
  literal to JSON without changing any field or value. The weights in the adapter come from the
  JSDoc of `clients/derivatives-trading-usds-futures/src/rest-api/modules/market-data-api.ts`
  in the same commit (each links back to the developers.binance.com page above).
* Payloads that the documentation does not show (an array of several symbols, a USDC-quoted
  perpetual in exchangeInfo, consecutive aggTrades pages, 418/429/451 responses) are built
  inside the tests from these examples and are labelled there as synthetic.

## kraken/ — live public responses, trimmed

Captured from `https://futures.kraken.com` public endpoints on 2026-11-11 ~21:38 UTC
(`/derivatives/api/v3/tickers` trimmed to PF_XBTUSD, PF_XRPUSD and one non-perpetual,
`/derivatives/api/v3/history?symbol=PF_XRPUSD` trimmed to 5 trades,
`/api/history/v3/market/PF_XRPUSD/executions?count=3`). No account, no key.

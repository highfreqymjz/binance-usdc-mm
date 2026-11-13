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

## l2/ — WebSocket documentation examples (NOT live messages)

Copied on 2026-11-13 (UTC) from the Markdown versions of the official documentation pages
(`<page>.md`). Each file is the text of one JSON example block; the only change is that
`// comment` lines inside Coinbase examples were removed. Used by `tests/test_l2.py`.

| file | page |
|---|---|
| kraken_futures/book_subscribed, book_snapshot, book_delta, error | https://docs.kraken.com/exchange/api-reference/futures-websocket/book |
| kraken_futures/trade_snapshot, trade | https://docs.kraken.com/exchange/api-reference/futures-websocket/trade |
| kraken_futures/ticker_subscribed, ticker | https://docs.kraken.com/exchange/api-reference/futures-websocket/ticker |
| kraken_futures/heartbeat | https://docs.kraken.com/exchange/api-reference/futures-websocket/heartbeat |
| coinbase/heartbeat, ticker, match | https://docs.cdp.coinbase.com/exchange/websocket-feed/channels |
| coinbase/subscriptions | https://docs.cdp.coinbase.com/exchange/websocket-feed/overview |
| kraken_spot/ticker_subscribe_ack, ticker_snapshot, ticker_update | https://docs.kraken.com/exchange/api-reference/spot-websocket-v2/ticker |
| kraken_spot/trade_subscribe_ack, trade_snapshot, trade_update | https://docs.kraken.com/exchange/api-reference/spot-websocket-v2/trade |
| kraken_spot/book_snapshot, book_update | https://docs.kraken.com/exchange/api-reference/spot-websocket-v2/book |
| kraken_spot/heartbeat, pong, status | https://docs.kraken.com/exchange/api-reference/spot-websocket-v2/{heartbeat,ping,status} |
| kraken_spot/checksum_guide_snapshot | https://docs.kraken.com/exchange/guides/websockets/book-checksum-v2 |

(docs.kraken.com/api/docs/... URLs redirect to the exchange/api-reference pages above.)

Notes:
* The checksum guide example reproduces its stated CRC32 (3310070434) with `l2book.KrakenSpotBook`.
* The `book` page's own snapshot/update examples print prices without the pair's trailing
  zeros (e.g. `0.566`), so their `checksum` values cannot be reproduced from the text; the
  tests only parse them. On the live feed the trailing zeros are present and every checksum
  of the trial runs matched (see README).
* The Coinbase `match` example documents `side` as the maker side.

## l2/bn-20261113-03-r1794538881-DOGEUSDC-excerpt.ndjson.gz — live Binance USD-M messages, excerpt

Real messages, not documentation examples. Cut from the server recording
`bn-20261113-03-r1794538881.ndjson.gz` (sha256
`6f1f0798ee9f768fce7870bcd1339c61627e379ca43fab82a94680d412338fb2`), recorded by
`record_l2.py --bn default` on a server that may connect to Binance (not on this machine;
no Binance host was contacted while writing these tests). Kept lines, unchanged and in
recorded order: the `start`/`connect`/`subscribe_sent`/`subscribed` markers, the
subscription ack, every DOGEUSDC `depthUpdate` up to the 12th after the DOGEUSDC REST
`snapshot` marker, and seven DOGEUSDC `bookTicker` messages after it. Every other symbol
was removed. 32 lines, 13,479 bytes gzip.

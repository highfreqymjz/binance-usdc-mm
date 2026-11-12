Binance USDⓈ-M Futures examples taken from the official documentation
(legacy docs pages, retrieved 2026-11-11). The values are the documentation's
own sample values; only the `// ...` field comments were removed so the files
parse as JSON, and the field order of the pages is kept. Tests substitute the
symbol (and the margin/quote asset where a test needs a USDC contract) and say
so where they do. These are documentation samples, NOT captured live traffic:
nothing here has been verified against the real venue.

- depthUpdate.json:
  https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-market-streams/Diff-Book-Depth-Streams
- bookTicker.json:
  https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-market-streams/Individual-Symbol-Book-Ticker-Streams
- aggTrade.json:
  https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-market-streams/Aggregate-Trade-Streams
- markPriceUpdate.json:
  https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-market-streams/Mark-Price-Stream
- depthSnapshot.json:
  https://developers.binance.com/docs/derivatives/usds-margined-futures/market-data/rest-api/Order-Book
- exchangeInfo.json (the page shows one `symbols` element and abbreviates
  `assets`; `assets` is left empty here):
  https://developers.binance.com/docs/derivatives/usds-margined-futures/market-data/rest-api/Exchange-Information
  The PERCENT_PRICE and MAX_NUM_ORDERS rules (a buy at or below markPrice ×
  multiplierUp, a sell at or above markPrice × multiplierDown; the open-order
  limit per symbol, algo orders included) are from the Filters section of
  https://developers.binance.com/docs/derivatives/usds-margined-futures/common-definition
  (read 2026-11-11); its example values are the ones in this exchangeInfo.
- serverTime.json:
  https://developers.binance.com/docs/derivatives/usds-margined-futures/market-data/rest-api/Check-Server-Time
- listenKeyExpired.json:
  https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams/Event-User-Data-Stream-Expired
- ORDER_TRADE_UPDATE.json:
  https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams/Event-Order-Update
- newOrder.json:
  https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api
- countdownCancelAll.json:
  https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/Auto-Cancel-All-Open-Orders
- commissionRate.json:
  https://developers.binance.com/docs/derivatives/usds-margined-futures/account/rest-api/User-Commission-Rate
- accountConfig.json:
  https://developers.binance.com/docs/derivatives/usds-margined-futures/account/rest-api/Account-Config
- symbolConfig.json:
  https://developers.binance.com/docs/derivatives/usds-margined-futures/account/rest-api/Symbol-Config

WebSocket routing, connection lifetime and ping rules (no sample frame):
https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-market-streams
Pages were read through `developers.binance.com/legacy-docs/derivatives/...`;
the `docs/derivatives/...` addresses above redirect to the new site.

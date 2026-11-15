**Historical protocol-fixture provenance only.** The files listed below are official documentation examples, not live Binance account/market facts, model-calibration observations, order results, or Real admission evidence. Under [the final design](../../../../../docs/FINAL_SYSTEM_DESIGN.md) §14/§17, obsolete synthetic/test-only fixtures are candidates for deletion when their code callers are removed. Retain this provenance until then; do not create a new simulation/test platform.

---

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

Account and user-data examples added 2026-11-11, read through
`https://developers.binance.com/legacy-docs/derivatives/usds-margined-futures/...`
(same paths as below). Only `// ...` comments were removed, unless a line here
says otherwise. Documentation samples, NOT live traffic; not verified against
the real venue.

- positionRisk_v3_one_way.json: the "For One-way position mode" example of
  https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/Position-Information-V3
  The page says "only symbol that has position or open orders will be
  returned"; it shows no example of the empty (flat) response, so tests that
  need one use `[]` and say so.
- account_v3_single_asset.json: the "single-asset mode" example of
  https://developers.binance.com/docs/derivatives/usds-margined-futures/account/rest-api/Account-Information-V3
  The sample is not valid JSON as published. Repairs, syntax only, no value
  changed: a comma added after the top-level `"maxWithdrawAmount"` and after
  each asset's `"crossUnPnl"`; the trailing comma after the last asset
  removed; non-breaking spaces and one NUL character from the page markup
  (between the two asset objects) removed.
- User-data events listed under
  https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams
  (page names below are under `user-data-streams/`):
  - TRADE_LITE.json: Event-Trade-Lite. The trailing comma after `"i"`
    removed (syntax only).
  - MARGIN_CALL.json: Event-Margin-Call.
  - ACCOUNT_CONFIG_UPDATE_leverage.json, ACCOUNT_CONFIG_UPDATE_multi_assets.json:
    the two payloads of
    Event-Account-Configuration-Update-previous-Leverage-Update.
  - CONDITIONAL_ORDER_TRIGGER_REJECT.json: Event-Conditional-Order-Trigger-Reject.
    The trailing comma after `"r"` removed (syntax only).
  - STRATEGY_UPDATE.json: Event-STRATEGY-UPDATE.
  - GRID_UPDATE.json: Event-GRID-UPDATE (the page marks it deprecated).
  - ALGO_UPDATE.json: Event-Algo-Order-Update.
  - ACCOUNT_UPDATE.json: Event-Balance-and-Position-Update. A full-width
    comma (U+FF0C) between the first two position objects replaced by `,`
    (syntax only).
  listenKeyExpired and ORDER_TRADE_UPDATE are the files listed above.
- allOrders.json: https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/All-Orders
- userTrades.json: https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/Account-Trade-List
- The special client order ids ("autoclose-" liquidation, "adl_autoclose" ADL,
  "settlement_autoclose-" delivery/delisting settlement) are quoted from the
  ORDER_TRADE_UPDATE and TRADE_LITE pages; the Order-Update page adds that a
  liquidated user sees `c` as "autoclose-XXX" and an ADL as "adl_autoclose".
- income.json: https://developers.binance.com/docs/derivatives/usds-margined-futures/account/rest-api/Get-Income-History
  The incomeType list used by `binance_history_facts::BINANCE_INCOME_TYPES` is the
  `incomeType` parameter row of the same page (23 names, spelling as
  published, including `DELIVERED_SETTELMENT`). The page defines the names
  only, not their meaning.

Loopback venue double templates added 2026-11-12, read through
`https://developers.binance.com/legacy-docs/derivatives/usds-margined-futures/...`
(same paths as below). Only `// ...` comments were removed; no value changed.
The double (`src/venue_double/binance.rs`, test builds only) substitutes
ids, quantities, prices, times, the symbol and the margin asset per request.
Documentation samples, NOT live traffic; not verified against the real venue.

Further uses by the double (added 2026-11-12, no new fixture file):
TRADE_LITE.json and MARGIN_CALL.json are its event templates, with the same
substitutions (MARGIN_CALL also gets position side BOTH and margin type
ISOLATED, as the binding requires). Self-made, not documentation examples:
the zero TRANSFER rows that pad an income page to the requested `limit`
(income.json's TRANSFER example with `income` "0.00000000" and synthetic
`tranId`s), and the `X-MBX-ORDER-COUNT-10S` values the double reports in
one fault test (the header name is documented, the values are not).

- listenKey.json: user-data-streams/Start-User-Data-Stream.
- listenKeyKeepalive.json: user-data-streams/Keepalive-User-Data-Stream.
- cancelOrder.json: trade/rest-api/Cancel-Order.
- modifyOrder.json: trade/rest-api/Modify-Order.
- queryOrder.json: trade/rest-api/Query-Order.
- openOrders.json: trade/rest-api/Current-All-Open-Orders.
- premiumIndex.json: the single-symbol example of market-data/rest-api/Mark-Price.
- error.json: the error payload example at the top of error-code
  (`{"code":-1121,"msg":"Invalid symbol."}`).
- errorMessages.json: not one example but a list of message strings, each
  copied as published: -1000, -1003 (its first variant, `%s` left as
  published), -1021, -1022, -1125, -2013, -5022 from error-code; -2011 is the quoted "Unknown order sent" of its row; -1008 is
  the HTTP 503 variant quoted in general-info ("Request throttled by
  system-level protection. ..."). The live messages may differ.
